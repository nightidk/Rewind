use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};

const FOOTER: &[u8; 16] = b"REWIND_SETUP_V1!";
const FOOTER_SIZE: u64 = 8 + FOOTER.len() as u64;
const MAX_MEMBER: u64 = 512 * 1024 * 1024;
pub(crate) const LIBRARIES: [&str; 9] = [
    "rewind-ffmpeg.dll",
    "avcodec-63.dll",
    "avdevice-63.dll",
    "avfilter-12.dll",
    "avformat-63.dll",
    "avutil-61.dll",
    "swresample-7.dll",
    "swscale-10.dll",
    "FFmpeg-LICENSE.txt",
];

pub(crate) fn extract_portable(archive: &Path, directory: &Path) -> Result<()> {
    const MODULES: [&str; 7] = [
        "avcodec",
        "avdevice",
        "avfilter",
        "avformat",
        "avutil",
        "swresample",
        "swscale",
    ];
    let mut archive =
        zip::ZipArchive::new(File::open(archive)?).context("Invalid Rewind portable ZIP")?;
    ensure!(archive.len() <= 32, "Too many files in the portable ZIP");
    let runtime = directory.join("ffmpeg-native");
    fs::create_dir(&runtime)?;
    let mut total = 0_u64;
    let mut modules = [false; MODULES.len()];
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name().replace('\\', "/");
        if name == "ffmpeg-native/" && entry.is_dir() {
            continue;
        }
        ensure!(entry.is_file(), "Invalid portable ZIP entry: {name}");
        let path = if name == "Rewind.exe" {
            directory.join(&name)
        } else {
            let member = name
                .strip_prefix("ffmpeg-native/")
                .with_context(|| format!("Invalid portable ZIP entry: {name}"))?;
            if member != "rewind-ffmpeg.dll" && member != "FFmpeg-LICENSE.txt" {
                let module = member
                    .strip_suffix(".dll")
                    .and_then(|stem| stem.rsplit_once('-'))
                    .filter(|(_, major)| {
                        !major.is_empty() && major.bytes().all(|byte| byte.is_ascii_digit())
                    })
                    .and_then(|(stem, _)| MODULES.iter().position(|&name| name == stem))
                    .with_context(|| format!("Invalid portable ZIP entry: {name}"))?;
                ensure!(
                    !modules[module],
                    "Duplicate FFmpeg module in the portable ZIP: {name}"
                );
                modules[module] = true;
            }
            runtime.join(member)
        };
        let size = entry.size();
        total = total
            .checked_add(size)
            .context("Invalid portable ZIP size")?;
        ensure!(
            (1..=MAX_MEMBER).contains(&size) && total <= 2 * MAX_MEMBER,
            "Invalid size for {name}"
        );
        copy_file(&mut (&mut entry).take(size + 1), &path, size)?;
    }
    ensure!(
        directory.join("Rewind.exe").is_file()
            && runtime.join("rewind-ffmpeg.dll").is_file()
            && runtime.join("FFmpeg-LICENSE.txt").is_file()
            && modules.into_iter().all(|module| module),
        "The portable ZIP is missing Rewind or its FFmpeg libraries"
    );
    Ok(())
}

pub fn build(executable: &Path, output: &Path) -> Result<()> {
    let directory = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let libraries = executable.with_file_name("ffmpeg-native");
    let mut output_file = tempfile::NamedTempFile::new_in(directory)?;
    let executable_size = io::copy(&mut File::open(executable)?, &mut output_file)?;
    let mut compressed = DeflateEncoder::new(&mut output_file, Compression::default());
    for name in LIBRARIES {
        let path = libraries.join(name);
        let mut input = File::open(&path).with_context(|| format!("Missing {}", path.display()))?;
        let size = input.metadata()?.len();
        ensure!((1..=MAX_MEMBER).contains(&size), "Invalid size for {name}");
        compressed.write_all(&size.to_le_bytes())?;
        ensure!(
            io::copy(&mut input, &mut compressed)? == size,
            "{name} changed during packaging"
        );
    }
    compressed.finish()?;
    output_file.write_all(&executable_size.to_le_bytes())?;
    output_file.write_all(FOOTER)?;
    output_file.as_file().sync_all()?;
    output_file.persist(output)?;
    Ok(())
}

pub struct Package {
    file: File,
    executable_size: u64,
    compressed_size: u64,
}

impl Package {
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        if size < FOOTER_SIZE {
            return Ok(None);
        }
        file.seek(SeekFrom::End(-(FOOTER_SIZE as i64)))?;
        let executable_size = read_size(&mut file)?;
        let mut marker = [0; FOOTER.len()];
        file.read_exact(&mut marker)?;
        if &marker != FOOTER {
            return Ok(None);
        }
        ensure!(
            (1..size - FOOTER_SIZE).contains(&executable_size),
            "Invalid Rewind installer package"
        );
        Ok(Some(Self {
            file,
            executable_size,
            compressed_size: size - executable_size - FOOTER_SIZE,
        }))
    }

    pub fn extract_with_progress(mut self, directory: &Path, report: impl FnMut(u8)) -> Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        let mut input = ProgressReader {
            reader: self.file,
            consumed: 0,
            total: self.executable_size + self.compressed_size,
            percent: None,
            report,
        };
        let mut executable = (&mut input).take(self.executable_size);
        copy_file(
            &mut executable,
            directory.join("Rewind.exe").as_path(),
            self.executable_size,
        )?;
        let runtime = directory.join("ffmpeg-native");
        fs::create_dir(&runtime)?;
        let mut compressed = DeflateDecoder::new(input.take(self.compressed_size));
        for name in LIBRARIES {
            let size = read_size(&mut compressed)?;
            ensure!((1..=MAX_MEMBER).contains(&size), "Invalid size for {name}");
            copy_file(&mut (&mut compressed).take(size), &runtime.join(name), size)?;
        }
        ensure!(compressed.read(&mut [0])? == 0, "Unexpected installer data");
        Ok(())
    }
}

struct ProgressReader<R, F> {
    reader: R,
    consumed: u64,
    total: u64,
    percent: Option<u8>,
    report: F,
}

impl<R: Read, F: FnMut(u8)> Read for ProgressReader<R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let bytes = self.reader.read(buffer)?;
        self.consumed += bytes as u64;
        let percent = (self.consumed.saturating_mul(100) / self.total) as u8;
        if self.percent != Some(percent) {
            self.percent = Some(percent);
            (self.report)(percent);
        }
        Ok(bytes)
    }
}

fn read_size(input: &mut impl Read) -> Result<u64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn copy_file(input: &mut impl Read, path: &Path, expected: u64) -> Result<()> {
    let mut output = File::create_new(path)?;
    ensure!(
        io::copy(input, &mut output)? == expected,
        "Incomplete {}",
        path.display()
    );
    output.sync_all()?;
    Ok(())
}

#[cfg(test)]
#[test]
fn installer_package_preserves_the_executable_and_separate_libraries() -> Result<()> {
    let root = tempfile::tempdir()?;
    let executable = root.path().join("Rewind.exe");
    let libraries = root.path().join("ffmpeg-native");
    fs::write(&executable, b"executable")?;
    fs::create_dir(&libraries)?;
    for name in LIBRARIES {
        fs::write(libraries.join(name), name)?;
    }
    assert!(Package::open(&executable)?.is_none());
    let installer = root.path().join("Rewind-Setup.exe");
    build(&executable, &installer)?;
    let output = root.path().join("installed");
    fs::create_dir(&output)?;
    let mut progress = Vec::new();
    Package::open(&installer)?
        .context("missing package")?
        .extract_with_progress(&output, |percent| progress.push(percent))?;
    assert_eq!(progress.last(), Some(&100));
    assert!(progress.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(fs::read(output.join("Rewind.exe"))?, b"executable");
    for name in LIBRARIES {
        assert_eq!(
            fs::read(output.join("ffmpeg-native").join(name))?,
            name.as_bytes()
        );
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn portable_archive_unpacks_only_the_expected_program_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let archive = root.path().join("portable.zip");
    let write_archive = |extra: Option<&str>| -> Result<()> {
        let mut writer = zip::ZipWriter::new(File::create(&archive)?);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("Rewind.exe", options)?;
        writer.write_all(b"new program")?;
        for library in LIBRARIES {
            writer.start_file(format!("ffmpeg-native/{library}"), options)?;
            writer.write_all(library.as_bytes())?;
        }
        if let Some(name) = extra {
            writer.start_file(name, options)?;
            writer.write_all(b"unexpected")?;
        }
        writer.finish()?;
        Ok(())
    };
    let staged = root.path().join("staged");
    fs::create_dir(&staged)?;
    write_archive(None)?;
    extract_portable(&archive, &staged)?;
    assert_eq!(fs::read(staged.join("Rewind.exe"))?, b"new program");
    assert!(staged.join("ffmpeg-native/rewind-ffmpeg.dll").is_file());

    let rejected = root.path().join("rejected");
    fs::create_dir(&rejected)?;
    write_archive(Some("ffmpeg-native/../settings.json"))?;
    assert!(extract_portable(&archive, &rejected).is_err());
    assert!(!rejected.join("settings.json").exists());
    Ok(())
}
