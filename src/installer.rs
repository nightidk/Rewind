use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::Serialize;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::Win32::UI::Shell::{FOLDERID_Programs, FOLDERID_Startup};
use windows::core::{HSTRING, PCWSTR, w};

use crate::localization::Locale;
use crate::settings::Settings;
use crate::setup_window::{self, Screen};
use crate::window_events::{ShutdownRequest, lock_profile, profile_is_locked};
use crate::{ffmpeg, recorder, setup_package, startup, updater};

const MARKER: &str = ".rewind-installation";
const REGISTRY_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Rewind";
const PROGRAM_FILES: [&str; 3] = ["Rewind.exe", "ffmpeg-native", MARKER];
const RELEASE_NOTES: &str = "release-notes-version";
const PROFILE_FOLDERS: [&str; 5] = ["clips", "buffers", "logs", "tools", "webview"];

#[derive(Clone)]
struct Installation {
    directory: PathBuf,
    legacy: PathBuf,
    settings: PathBuf,
    shortcut: PathBuf,
    startup: PathBuf,
    registry: HSTRING,
}

pub fn requires_libraries() -> bool {
    installed_directory().is_some()
}

pub fn is_installed(directory: &Path) -> bool {
    directory.join(MARKER).is_file() && directory.join("Rewind.exe").is_file()
}

pub fn installed_directory() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let directory = executable.parent()?;
    (executable.file_name()?.eq_ignore_ascii_case("Rewind.exe") && is_installed(directory))
        .then(|| directory.to_owned())
}

pub fn legacy_directory() -> Option<PathBuf> {
    dirs::data_local_dir().map(|local| local.join("Rewind"))
}

impl Installation {
    fn current_user() -> Result<Self> {
        let local = dirs::data_local_dir().context("Missing Local AppData")?;
        let registry = HSTRING::from(REGISTRY_KEY);
        let directory = registered_location(&registry)?
            .filter(|path| is_installed(path))
            .unwrap_or_else(|| local.join("Programs").join("Rewind"));
        Ok(Self {
            directory,
            legacy: local.join("Rewind"),
            settings: Settings::directory()?,
            shortcut: startup::known_folder(&FOLDERID_Programs)?.join("Rewind.lnk"),
            startup: startup::known_folder(&FOLDERID_Startup)?.join("Rewind.lnk"),
            registry,
        })
    }

    fn executable(&self) -> PathBuf {
        self.directory.join("Rewind.exe")
    }

    fn exists(&self) -> bool {
        is_installed(&self.directory)
    }

    fn lock(directory: &Path) -> Result<File> {
        let directory = directory.canonicalize()?;
        let started = Instant::now();
        let mut requested = false;
        loop {
            match lock_profile(&directory) {
                Ok(lock) => return Ok(lock),
                Err(error) if profile_is_locked(&error) => {
                    if !requested {
                        requested = ShutdownRequest::send(&directory)?;
                    }
                    let timeout = if requested {
                        Duration::from_secs(120)
                    } else {
                        Duration::from_secs(2)
                    };
                    if started.elapsed() >= timeout {
                        let message = if requested {
                            "Rewind ещё завершает работу. Дождитесь закрытия и попробуйте снова."
                        } else {
                            "Закройте Rewind через меню в трее и попробуйте снова."
                        };
                        return Err(error).context(Locale::system().text(message).into_owned());
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                Err(error) => return Err(error).context("Не удалось открыть папку данных Rewind"),
            }
        }
    }

    fn lock_legacy(&self) -> Result<Option<File>> {
        if self.legacy.is_dir() && self.legacy.canonicalize()? != self.directory.canonicalize()? {
            Self::lock(&self.legacy).map(Some)
        } else {
            Ok(None)
        }
    }

    fn install(
        &self,
        package: setup_package::Package,
        mut progress: impl FnMut(InstallProgress),
    ) -> Result<()> {
        progress(InstallProgress::new("prepare", 0));
        let parent = self
            .directory
            .parent()
            .context("Missing installer directory")?;
        fs::create_dir_all(parent)?;
        let job = tempfile::Builder::new()
            .prefix(".rewind-setup-")
            .tempdir_in(parent)?;
        let staged = job.path().join("new");
        let backup = job.path().join("previous");
        fs::create_dir(&staged)?;
        fs::create_dir(&backup)?;
        package.extract_with_progress(&staged, |percent| {
            let extract_percent = (u16::from(percent) * 4 / 5) as u8;
            progress(InstallProgress::new("extract", 5 + extract_percent));
        })?;
        fs::write(staged.join(MARKER), env!("CARGO_PKG_VERSION"))?;
        progress(InstallProgress::new("profile", 88));
        let new_directory = !self.directory.exists();
        fs::create_dir_all(&self.directory)?;
        ensure!(
            fs::symlink_metadata(&self.directory)?.file_attributes()
                & FILE_ATTRIBUTE_REPARSE_POINT.0
                == 0,
            "Выберите обычную папку для установки Rewind."
        );
        let registered = self.exists();
        ensure!(
            registered || reusable_directory(&self.directory)?,
            "Папка Rewind уже существует. Выберите другую папку установки."
        );
        let lock = Self::lock(&self.directory)?;
        let legacy = self.lock_legacy()?;
        let marker = self.legacy.join(RELEASE_NOTES);
        let copy_marker = legacy.is_some()
            && marker.try_exists()?
            && !self.directory.join(RELEASE_NOTES).try_exists()?;
        if copy_marker {
            fs::copy(&marker, staged.join(RELEASE_NOTES))?;
        }
        progress(InstallProgress::new("register", 95));
        let mut previous = Vec::new();
        let mut applied = Vec::new();
        let result = (|| -> Result<()> {
            park_program(&self.directory, &backup, &mut previous)?;
            for name in PROGRAM_FILES
                .into_iter()
                .chain(copy_marker.then_some(RELEASE_NOTES))
            {
                move_entry(&staged, &self.directory, name)?;
                applied.push(name);
            }
            startup::write_shortcut(&self.shortcut, &self.executable(), "")?;
            register(self)?;
            Settings::migrate(&self.settings, &[&self.directory, &self.legacy])
                .context("Не удалось перенести настройки Rewind в папку «Документы»")?;
            Ok(())
        })();
        if let Err(error) = result {
            let rollback = (|| -> Result<()> {
                restore_entries(&self.directory, &staged, &applied)?;
                restore_entries(&backup, &self.directory, &previous)?;
                if registered {
                    register(self)?;
                } else {
                    remove_file(&self.shortcut)?;
                    unregister(&self.registry)?;
                }
                Ok(())
            })();
            if let Err(rollback) = rollback {
                let recovery = job.into_path();
                return Err(error).context(format!(
                    "Could not restore the previous installation ({rollback:#}). Recovery files: {}",
                    recovery.display()
                ));
            }
            drop(lock);
            if new_directory {
                let _ = remove_file(&self.directory.join("rewind.lock"));
                let _ = fs::remove_dir(&self.directory);
            }
            return Err(error);
        }
        drop(lock);
        drop(legacy);
        if copy_marker {
            let _ = remove_file(&marker);
        }
        if self.settings.join(Settings::FILE).is_file()
            && let Ok(settings) = Settings::load(&self.settings)
            && settings.preferences.start_with_windows
        {
            startup::write_shortcut(&self.startup, &self.executable(), startup::ARGUMENT)?;
        }
        progress(InstallProgress::new("done", 100));
        Ok(())
    }

    fn uninstall(&self, delete_settings: bool) -> Result<()> {
        ensure!(self.exists(), "Rewind is not installed.");
        let lock = Self::lock(&self.directory)?;
        let _legacy = if self.legacy.join(Settings::FILE).try_exists()?
            && (delete_settings || !self.settings.join(Settings::FILE).try_exists()?)
        {
            self.lock_legacy()?
        } else {
            None
        };
        if !delete_settings {
            Settings::migrate(&self.settings, &[&self.directory, &self.legacy])
                .context("Не удалось сохранить настройки Rewind в папке «Документы»")?;
        }
        let clips = Settings::existing_directory(&[&self.settings, &self.directory, &self.legacy])?
            .and_then(|directory| Settings::load(directory).ok())
            .and_then(|settings| settings.output.canonicalize().ok());
        let settings_in_installation = self.settings.is_dir()
            && self.settings.canonicalize()? == self.directory.canonicalize()?;
        let parent = self
            .directory
            .parent()
            .context("Missing installer directory")?;
        let job = tempfile::Builder::new()
            .prefix(".rewind-remove-")
            .tempdir_in(parent)?;
        let removed = job.path().join("application");
        fs::create_dir(&removed)?;
        let mut previous = Vec::new();
        let result = (|| -> Result<()> {
            park_program(&self.directory, &removed, &mut previous)?;
            remove_file(&self.startup)?;
            remove_file(&self.shortcut)?;
            unregister(&self.registry)
        })();
        if let Err(error) = result {
            if let Err(rollback) = restore_entries(&removed, &self.directory, &previous) {
                let recovery = job.into_path();
                return Err(error).context(format!(
                    "Could not restore Rewind ({rollback}). Recovery files: {}",
                    recovery.display()
                ));
            }
            return Err(error);
        }
        drop(lock);
        remove_cache(&removed)?;
        job.close()?;
        if delete_settings {
            remove_file(&self.settings.join(Settings::FILE))?;
            remove_file(&self.legacy.join(Settings::FILE))?;
        }
        if delete_settings || !settings_in_installation {
            remove_file(&self.directory.join(Settings::FILE))?;
        }
        clean_data(&self.directory, clips.as_deref())
    }
}

fn registered_location(key: &HSTRING) -> Result<Option<PathBuf>> {
    let mut path = [0_u16; 32_768];
    let mut size = size_of_val(&path) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            w!("InstallLocation"),
            RRF_RT_REG_SZ,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    status.ok()?;
    let end = path
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(path.len());
    use std::os::windows::ffi::OsStringExt;
    let path = PathBuf::from(std::ffi::OsString::from_wide(&path[..end]));
    Ok(path.is_absolute().then_some(path))
}

fn reusable_directory(directory: &Path) -> Result<bool> {
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name();
        if ![
            "settings.json",
            "release-notes-version",
            "rewind.lock",
            "clips",
        ]
        .into_iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn move_entry(source: &Path, destination: &Path, name: impl AsRef<OsStr>) -> Result<()> {
    let name = name.as_ref();
    let from = source.join(name);
    let to = destination.join(name);
    retry_while_locked(|| fs::rename(&from, &to)).with_context(|| {
        format!("{} ({})", Locale::system().text("Не удалось переместить файлы Rewind. Закройте программы и терминалы, открытые в папке установки, и попробуйте снова."), name.to_string_lossy())
    })
}

fn park_program(source: &Path, backup: &Path, moved: &mut Vec<&'static str>) -> Result<()> {
    for name in PROGRAM_FILES {
        if source.join(name).exists() {
            move_entry(source, backup, name)?;
            moved.push(name);
        }
    }
    Ok(())
}

fn restore_entries(source: &Path, destination: &Path, names: &[impl AsRef<OsStr>]) -> Result<()> {
    for name in names.iter().rev() {
        move_entry(source, destination, name)?;
    }
    Ok(())
}

pub(crate) fn replace_from_archive(target: &Path, archive: &Path, version: &Version) -> Result<()> {
    ensure!(
        target.is_absolute()
            && target.is_file()
            && target
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
        "Missing Rewind executable to update"
    );
    let directory = target.parent().context("Missing Rewind directory")?;
    let name = target
        .file_name()
        .context("Missing Rewind executable name")?;
    let installed = name.eq_ignore_ascii_case("Rewind.exe") && is_installed(directory);
    let job = tempfile::Builder::new()
        .prefix(".rewind-update-")
        .tempdir_in(directory)?;
    let staged = job.path().join("new");
    fs::create_dir(&staged)?;
    setup_package::extract_portable(archive, &staged)?;
    if name != "Rewind.exe" {
        fs::rename(staged.join("Rewind.exe"), staged.join(name))?;
    }
    let mut names = vec![name, OsStr::new("ffmpeg-native")];
    let registration = if installed {
        fs::write(staged.join(MARKER), version.to_string())?;
        names.push(OsStr::new(MARKER));
        let installation = Installation::current_user()?;
        (installation.directory.canonicalize()? == directory.canonicalize()?)
            .then_some(installation)
    } else {
        None
    };
    let profile = std::env::var_os("REWIND_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| installed.then(|| directory.to_owned()))
        .or_else(legacy_directory);
    let lock = profile
        .filter(|path| path.is_dir())
        .map(|path| Installation::lock(&path))
        .transpose()?;
    let mut registry_changed = false;
    let result = swap_portable_entries(directory, job, &names, || {
        if let Some(installation) = &registration {
            registry_changed = true;
            register(installation)?;
        }
        drop(lock);
        recorder::command(target).current_dir(directory).spawn()?;
        Ok(())
    });
    if let Err(error) = result {
        if registry_changed && let Some(installation) = &registration {
            let _ = register(installation);
        }
        return Err(error);
    }
    Ok(())
}

fn swap_portable_entries(
    directory: &Path,
    job: tempfile::TempDir,
    names: &[&OsStr],
    activate: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let staged = job.path().join("new");
    let backup = job.path().join("previous");
    fs::create_dir(&backup)?;
    let mut old = Vec::new();
    let mut new = Vec::new();
    let result = (|| -> Result<()> {
        for &name in names {
            if directory.join(name).try_exists()? {
                move_entry(directory, &backup, name)?;
                old.push(name);
            }
        }
        for &name in names {
            move_entry(&staged, directory, name)?;
            new.push(name);
        }
        activate()
    })();
    if let Err(error) = result {
        if let Err(rollback) = restore_entries(directory, &staged, &new)
            .and_then(|()| restore_entries(&backup, directory, &old))
        {
            let recovery = job.into_path();
            return Err(error).context(format!(
                "Could not restore Rewind ({rollback:#}). Recovery files: {}",
                recovery.display()
            ));
        }
        return Err(error);
    }
    Ok(())
}

#[derive(Clone, Copy, Serialize)]
pub struct InstallProgress {
    stage: &'static str,
    percent: u8,
}

impl InstallProgress {
    fn new(stage: &'static str, percent: u8) -> Self {
        Self { stage, percent }
    }
}

pub struct InstallPlan {
    source: PathBuf,
    installation: Installation,
}

impl InstallPlan {
    pub fn directory(&self) -> &Path {
        &self.installation.directory
    }

    pub fn can_choose_directory(&self) -> bool {
        !self.installation.exists()
    }

    pub fn install(
        &self,
        parent: Option<&Path>,
        progress: impl FnMut(InstallProgress),
    ) -> Result<PathBuf> {
        let mut installation = self.installation.clone();
        if let Some(parent) = parent {
            ensure!(self.can_choose_directory(), "Папка обновления уже выбрана.");
            ensure!(
                parent.is_absolute() && parent.is_dir(),
                "Выберите существующую папку установки."
            );
            installation.directory = parent.join("Rewind");
        }
        let package =
            setup_package::Package::open(&self.source)?.context("Invalid Rewind installer")?;
        installation.install(package, progress)?;
        Ok(installation.executable())
    }
}

pub fn dispatch() -> Result<bool> {
    let executable = std::env::current_exe()?;
    let mut arguments = std::env::args_os().skip(1);
    match arguments.next().as_deref().and_then(|value| value.to_str()) {
        Some("--make-installer") => {
            let destination =
                PathBuf::from(arguments.next().context("Missing installer output path")?);
            setup_package::build(&executable, &destination)?;
        }
        Some("--uninstall") => {
            let install = Installation::current_user()?;
            ensure!(
                install.exists()
                    && executable.canonicalize()? == install.executable().canonicalize()?,
                "Run uninstall for the installed copy of Rewind."
            );
            // Windows Settings may launch the uninstaller with the installation as its working directory.
            // WebView2 children must inherit a directory that uninstall will not be trying to remove.
            std::env::set_current_dir(std::env::temp_dir())?;
            if let Some(delete_settings) = setup_window::show(Screen::Remove)? {
                let helper = tempfile::Builder::new()
                    .prefix("Rewind-Uninstall-")
                    .suffix(".exe")
                    .tempfile()?;
                {
                    let mut input = File::open(&executable)?;
                    let mut output = helper.as_file();
                    std::io::copy(&mut input, &mut output)?;
                }
                let path = helper.into_temp_path();
                run_helper(
                    &path,
                    &format!(
                        "--remove-installed {} {}",
                        std::process::id(),
                        u8::from(delete_settings)
                    ),
                    false,
                )?;
                let _ = path.keep()?;
            }
        }
        Some("--remove-installed") => {
            let pid = parse_pid(arguments.next())?;
            let delete_settings = arguments.next().is_some_and(|value| value == "1");
            let result = wait_for_exit(pid)
                .and_then(|()| Installation::current_user()?.uninstall(delete_settings));
            match result {
                Ok(()) => {
                    setup_window::show(Screen::Removed)?;
                }
                Err(error) => {
                    setup_window::show(Screen::RemoveFailed {
                        detail: &format!("{error:#}"),
                    })?;
                    std::process::exit(1);
                }
            }
        }
        Some("--apply-portable-update") => updater::apply_portable(&executable)?,
        Some("--apply-update") => {
            let pid = parse_pid(arguments.next())?;
            let size = arguments
                .next()
                .and_then(|value| value.into_string().ok())
                .context("Missing update size")?
                .parse()?;
            let digest = arguments
                .next()
                .and_then(|value| value.into_string().ok())
                .context("Missing update checksum")?;
            updater::verify(&executable, size, &digest)?;
            wait_for_exit(pid)?;
            install(executable, true)?;
        }
        _ => {
            if setup_package::Package::open(&executable)?.is_none() {
                return Ok(false);
            }
            install(executable, false)?;
        }
    }
    Ok(true)
}

fn install(source: PathBuf, update: bool) -> Result<()> {
    let plan = InstallPlan {
        source,
        installation: Installation::current_user()?,
    };
    let executable = if update && !plan.can_choose_directory() {
        Some(plan.install(None, |_| {})?)
    } else {
        setup_window::install(plan)?
    };
    if let Some(executable) = executable {
        recorder::command(&executable).spawn()?;
    }
    Ok(())
}

fn parse_pid(value: Option<std::ffi::OsString>) -> Result<u32> {
    Ok(value
        .and_then(|value| value.into_string().ok())
        .context("Missing Rewind process ID")?
        .parse()?)
}

pub(crate) fn wait_for_exit(pid: u32) -> Result<()> {
    let handle = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(handle) => handle,
        Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let result = unsafe { WaitForSingleObject(handle, 30_000) };
    unsafe { CloseHandle(handle)? };
    ensure!(result == WAIT_OBJECT_0, "Rewind is still running");
    Ok(())
}

// The Windows shell waits for the temporary GUI helper and unlinks it after its image is closed.
pub fn run_helper(executable: &Path, args: &str, remove_directory: bool) -> Result<()> {
    let folder = executable.parent().context("Missing helper directory")?;
    let cleanup = if remove_directory {
        r#" & rmdir "%REWIND_HELPER_DIR%""#
    } else {
        ""
    };
    recorder::command(&ffmpeg::system_directory()?.join("cmd.exe"))
        .args(["/d", "/q", "/v:off", "/s", "/c"])
        .raw_arg(format!(r#""start "" /b /wait "%REWIND_HELPER_EXE%" {args} & del /f /q "%REWIND_HELPER_EXE%"{cleanup}""#))
        .current_dir(std::env::temp_dir())
        .env("REWIND_HELPER_EXE", executable)
        .env("REWIND_HELPER_DIR", folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn register(installation: &Installation) -> Result<()> {
    let executable = installation.executable();
    let uninstall = format!("\"{}\" --uninstall", executable.display());
    let version = fs::read_to_string(installation.directory.join(MARKER))?;
    let values = [
        (w!("DisplayName"), HSTRING::from("Rewind")),
        (w!("DisplayVersion"), HSTRING::from(version)),
        (w!("Publisher"), HSTRING::from("nightidk")),
        (
            w!("InstallLocation"),
            HSTRING::from(installation.directory.as_os_str()),
        ),
        (w!("DisplayIcon"), HSTRING::from(executable.as_os_str())),
        (w!("UninstallString"), HSTRING::from(uninstall)),
    ];
    let mut key = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &installation.registry,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
        .ok()?;
    }
    let result = values.into_iter().try_for_each(|(name, value)| {
        let bytes =
            unsafe { std::slice::from_raw_parts(value.as_ptr().cast(), (value.len() + 1) * 2) };
        unsafe { RegSetValueExW(key, name, None, REG_SZ, Some(bytes)).ok() }
    });
    unsafe { RegCloseKey(key).ok()? };
    result?;
    Ok(())
}

fn unregister(key: &HSTRING) -> Result<()> {
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key) };
    if status != ERROR_FILE_NOT_FOUND {
        status.ok()?;
    }
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn clean_data(directory: &Path, clips: Option<&Path>) -> Result<()> {
    // The user can place their clips under the installation directory.
    for name in PROFILE_FOLDERS.into_iter().filter(|name| *name != "clips") {
        let path = directory.join(name);
        if clips.is_some_and(|clips| {
            clips.starts_with(&path)
                || path
                    .canonicalize()
                    .is_ok_and(|path| clips.starts_with(path))
        }) {
            continue;
        }
        remove_cache(&path)?;
    }
    for name in ["rewind.lock", RELEASE_NOTES] {
        remove_file(&directory.join(name))?;
    }
    if directory.read_dir()?.next().is_none() {
        fs::remove_dir(directory)?;
    }
    Ok(())
}

fn remove_cache(path: &Path) -> Result<()> {
    match retry_while_locked(|| fs::remove_dir_all(path)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Could not remove {}", path.display())),
    }
}

fn retry_while_locked<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let result = operation();
        if !matches!(&result, Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)))
            || Instant::now() >= deadline
        {
            return result;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
#[test]
fn clean_data_keeps_clips_inside_a_runtime_directory() -> Result<()> {
    let root = tempfile::tempdir()?;
    let clips = root.path().join("logs");
    fs::create_dir(&clips)?;
    fs::write(clips.join("clip.mp4"), b"clip")?;
    fs::create_dir(root.path().join("buffers"))?;
    clean_data(root.path(), Some(&clips.canonicalize()?))?;
    assert!(clips.join("clip.mp4").is_file());
    assert!(!root.path().join("buffers").exists());
    Ok(())
}

#[cfg(test)]
#[test]
fn portable_update_keeps_data_and_rolls_back_if_restart_fails() -> Result<()> {
    let root = tempfile::tempdir()?;
    let directory = root.path().join("Rewind");
    fs::create_dir(&directory)?;
    let executable = directory.join("Rewind.exe");
    let runtime = directory.join("ffmpeg-native");
    fs::write(&executable, b"old executable")?;
    fs::create_dir(&runtime)?;
    fs::write(runtime.join("old.dll"), b"old library")?;
    fs::write(directory.join("settings.json"), b"settings")?;
    let stage = || -> Result<tempfile::TempDir> {
        let job = tempfile::tempdir_in(&directory)?;
        let files = job.path().join("new");
        fs::create_dir_all(files.join("ffmpeg-native"))?;
        fs::write(files.join("Rewind.exe"), b"new executable")?;
        fs::write(files.join("ffmpeg-native/new.dll"), b"new library")?;
        Ok(job)
    };
    let names = [OsStr::new("Rewind.exe"), OsStr::new("ffmpeg-native")];
    let error = swap_portable_entries(&directory, stage()?, &names, || {
        anyhow::bail!("restart failed")
    });
    assert!(error.is_err());
    assert_eq!(fs::read(&executable)?, b"old executable");
    assert!(runtime.join("old.dll").is_file());

    swap_portable_entries(&directory, stage()?, &names, || Ok(()))?;
    assert_eq!(fs::read(executable)?, b"new executable");
    assert!(runtime.join("new.dll").is_file());
    assert!(!runtime.join("old.dll").exists());
    assert_eq!(fs::read(directory.join("settings.json"))?, b"settings");
    Ok(())
}

#[cfg(test)]
#[test]
fn install_updates_the_complete_bundle_and_uninstall_removes_it() -> Result<()> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    use windows::Win32::System::Registry::{KEY_READ, RegOpenKeyExW};

    let root = tempfile::tempdir()?;
    let registry = HSTRING::from(format!(
        "Software\\RewindSetupTest-{}",
        root.path()
            .file_name()
            .context("test directory name")?
            .to_string_lossy()
    ));
    struct Cleanup(HSTRING);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = unregister(&self.0);
        }
    }
    let _cleanup = Cleanup(registry.clone());
    let with_registration = |expected: bool| -> Result<()> {
        let mut value = HKEY::default();
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &registry, Some(0), KEY_READ, &mut value) };
        if expected {
            status.ok()?;
            unsafe { RegCloseKey(value).ok()? };
        } else {
            assert_eq!(status, ERROR_FILE_NOT_FOUND);
        }
        Ok(())
    };
    let mut installation = Installation {
        directory: root.path().join("Programs/Rewind"),
        legacy: root.path().join("Data/Rewind"),
        settings: root.path().join("Documents/Rewind"),
        shortcut: root.path().join("Shortcuts/Rewind.lnk"),
        startup: root.path().join("Startup/Rewind.lnk"),
        registry: registry.clone(),
    };
    let source = root.path().join("build.exe");
    let runtime = root.path().join("ffmpeg-native");
    fs::create_dir(&runtime)?;
    for library in setup_package::LIBRARIES {
        fs::write(runtime.join(library), library)?;
    }
    let build = |exe: &[u8], dll: &[u8]| -> Result<setup_package::Package> {
        let installer = root.path().join("Rewind-Setup.exe");
        fs::write(&source, exe)?;
        fs::write(runtime.join("rewind-ffmpeg.dll"), dll)?;
        setup_package::build(&source, &installer)?;
        setup_package::Package::open(&installer)?.context("installer package")
    };
    let legacy = &installation.legacy;
    fs::create_dir_all(legacy)?;
    fs::write(legacy.join("settings.json"), b"preserved user settings")?;
    fs::write(legacy.join("release-notes-version"), b"0.6.1")?;
    let mut progress = Vec::new();
    installation.install(build(b"first exe", b"first dll")?, |step| {
        progress.push(step.percent)
    })?;
    assert_eq!(progress.first(), Some(&0));
    assert_eq!(progress.last(), Some(&100));
    assert!(progress.contains(&85));
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    with_registration(true)?;
    assert_eq!(
        registered_location(&registry)?.as_deref(),
        Some(installation.directory.as_path())
    );
    assert!(installation.shortcut.is_file());

    let settings = installation.settings.join(Settings::FILE);
    let clips = installation.directory.join("clips");
    let clip = clips.join("Replay-test.mp4");
    assert!(!legacy.join("settings.json").exists());
    assert!(!installation.directory.join(Settings::FILE).exists());
    assert_eq!(fs::read(&settings)?, b"preserved user settings");
    assert_eq!(
        fs::read(installation.directory.join("release-notes-version"))?,
        b"0.6.1"
    );
    fs::create_dir(&clips)?;
    fs::write(&clip, b"preserved clip")?;
    installation.install(build(b"updated exe", b"updated dll")?, |_| {})?;
    let installed_dll = installation
        .directory
        .join("ffmpeg-native/rewind-ffmpeg.dll");
    assert_eq!(fs::read(installation.executable())?, b"updated exe");
    assert_eq!(fs::read(&installed_dll)?, b"updated dll");
    assert_eq!(fs::read(&settings)?, b"preserved user settings");

    let shortcut = installation.shortcut.clone();
    let invalid_parent = root.path().join("not-a-directory");
    fs::write(&invalid_parent, b"file")?;
    installation.shortcut = invalid_parent.join("Rewind.lnk");
    assert!(
        installation
            .install(build(b"broken exe", b"broken dll")?, |_| {})
            .is_err()
    );
    assert_eq!(fs::read(installation.executable())?, b"updated exe");
    assert_eq!(fs::read(&installed_dll)?, b"updated dll");
    installation.shortcut = shortcut;
    let pinned = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .open(installation.executable())?;
    let error = fs::rename(&installation.directory, root.path().join("locked-install"))
        .expect_err("Windows must refuse to move the installation while the executable is open");
    assert!(matches!(error.raw_os_error(), Some(5 | 32 | 33)));
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(350));
        drop(pinned);
    });
    let removed = installation.uninstall(false);
    release.join().expect("release the open executable");
    removed?;
    with_registration(false)?;
    assert!(!installation.executable().exists());
    assert!(!installation.shortcut.exists());
    assert!(settings.exists());
    assert_eq!(fs::read(&clip)?, b"preserved clip");

    installation.install(build(b"reinstalled exe", b"reinstalled dll")?, |_| {})?;
    assert_eq!(fs::read(&settings)?, b"preserved user settings");
    installation.uninstall(true)?;
    assert!(!settings.exists());
    assert_eq!(fs::read(clip)?, b"preserved clip");
    Ok(())
}

#[cfg(test)]
#[test]
fn temporary_setup_helper_is_removed_after_it_exits() -> Result<()> {
    use std::time::{Duration, Instant};

    let root = tempfile::tempdir()?;
    let helper = root.path().join("Rewind & helper.exe");
    fs::copy(ffmpeg::system_directory()?.join("cmd.exe"), &helper)?;
    run_helper(&helper, "/d /c exit", true)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while root.path().exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!root.path().exists());
    Ok(())
}

#[cfg(test)]
#[test]
fn installer_requests_shutdown_and_waits_for_the_profile_lock() -> Result<()> {
    let root = tempfile::tempdir()?;
    let data = root.path().canonicalize()?;
    let runtime_lock = lock_profile(&data)?;
    let runtime_request = ShutdownRequest::listen(&data)?;
    thread::scope(|scope| -> Result<()> {
        let shutdown = scope.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if runtime_request.take() {
                    drop(runtime_lock);
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            false
        });
        let setup_lock = Installation::lock(&data);
        assert!(shutdown.join().expect("Rewind exit worker"));
        let _lock = setup_lock?;
        Ok(())
    })?;
    Ok(())
}
