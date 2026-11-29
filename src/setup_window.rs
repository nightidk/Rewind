use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::webview::{Color, NewWindowResponse};
use tauri::{State, Theme, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDCBF_CANCEL_BUTTON, TDCBF_OK_BUTTON,
    TDF_ALLOW_DIALOG_CANCELLATION, TaskDialogIndirect,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use crate::installer::{InstallPlan, InstallProgress};
use crate::localization::Locale;

#[derive(Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Screen<'a> {
    Install {
        directory: &'a Path,
        choose_directory: bool,
    },
    Remove,
    Removed,
    RemoveFailed {
        detail: &'a str,
    },
}

#[derive(Default)]
struct SetupState {
    decision: Mutex<Option<bool>>,
    plan: Option<Arc<InstallPlan>>,
    installed: Mutex<Option<PathBuf>>,
    busy: AtomicBool,
}

#[tauri::command]
fn setup_confirm(
    window: WebviewWindow,
    state: State<'_, Arc<SetupState>>,
    selected: bool,
) -> Result<(), String> {
    if window.label() != "setup" {
        return Err("Invalid setup window".into());
    }
    if state.busy.load(Ordering::Acquire) {
        return Err("Installation is running".into());
    }
    if state.plan.is_some()
        && state
            .installed
            .lock()
            .map_err(|error| error.to_string())?
            .is_none()
    {
        return Err("Installation has not finished".into());
    }
    let mut choice = state.decision.lock().map_err(|error| error.to_string())?;
    *choice = Some(selected);
    if let Err(error) = window.close() {
        *choice = None;
        return Err(error.to_string());
    }
    Ok(())
}

#[tauri::command]
async fn setup_install(
    window: WebviewWindow,
    state: State<'_, Arc<SetupState>>,
    parent: Option<PathBuf>,
    progress: Channel<InstallProgress>,
) -> Result<(), String> {
    if window.label() != "setup" {
        return Err("Invalid setup window".into());
    }
    let state = Arc::clone(state.inner());
    let plan = state.plan.clone().ok_or("No installation to perform")?;
    if state.busy.swap(true, Ordering::AcqRel) {
        return Err("Installation is already running".into());
    }
    let result = tauri::async_runtime::spawn_blocking({
        let state = Arc::clone(&state);
        move || -> Result<()> {
            let mut installed = state
                .installed
                .lock()
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            ensure!(installed.is_none(), "Installation has already finished");
            *installed = Some(plan.install(parent.as_deref(), |step| {
                let _ = progress.send(step);
            })?);
            Ok(())
        }
    })
    .await;
    state.busy.store(false, Ordering::Release);
    result
        .map_err(|error| error.to_string())?
        .map_err(|error| Locale::system().text(&format!("{error:#}")).into_owned())
}

pub fn install(plan: InstallPlan) -> Result<Option<PathBuf>> {
    ensure!(
        tauri::webview_version().is_ok(),
        "Для установки Rewind необходим Microsoft Edge WebView2."
    );
    let plan = Arc::new(plan);
    let state = Arc::new(SetupState {
        plan: Some(Arc::clone(&plan)),
        ..SetupState::default()
    });
    let screen = Screen::Install {
        directory: plan.directory(),
        choose_directory: plan.can_choose_directory(),
    };
    if run(screen, Arc::clone(&state))? == Some(true) {
        let executable = state
            .installed
            .lock()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?
            .take();
        return Ok(executable);
    }
    Ok(None)
}

pub fn show(screen: Screen<'_>) -> Result<Option<bool>> {
    run(screen, Arc::new(SetupState::default()))
}

fn run(screen: Screen<'_>, state: Arc<SetupState>) -> Result<Option<bool>> {
    let locale = Locale::system();
    let title = match screen {
        Screen::Install { .. } => locale.text("Установка Rewind"),
        Screen::Remove => locale.text("Удаление Rewind"),
        Screen::Removed => locale.text("Rewind удалён"),
        Screen::RemoveFailed { .. } => locale.text("Не удалось удалить Rewind"),
    };
    if tauri::webview_version().is_err() {
        return native_dialog(screen, locale, &title);
    }
    let payload = serde_json::json!({
        "screen": screen,
        "locale": locale,
        "version": env!("CARGO_PKG_VERSION"),
    });
    let profile = tempfile::Builder::new().prefix("Rewind-Setup-").tempdir()?;
    let app = tauri::Builder::default()
        .manage(Arc::clone(&state))
        .invoke_handler(tauri::generate_handler![
            setup_confirm,
            setup_install,
            crate::path_picker::browse_path
        ])
        .build(tauri::generate_context!())?;
    let installing = matches!(screen, Screen::Install { .. });
    let window = WebviewWindowBuilder::new(&app, "setup", WebviewUrl::App("setup.html".into()))
        .title(title)
        .theme(Some(Theme::Dark))
        .inner_size(568.0, if installing { 376.0 } else { 340.0 })
        .resizable(false)
        .decorations(false)
        .background_color(Color(0, 0, 0, 255))
        .center()
        .data_directory(profile.path().to_owned())
        .initialization_script(format!("window.rewindSetup = {payload};"))
        .on_navigation(|url| crate::local_page(url, &["/setup.html"]))
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()
        .context(
            "Не удалось открыть окно Rewind. Проверьте, установлен ли Microsoft Edge WebView2",
        )?;
    let running = Arc::clone(&state);
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event
            && running.busy.load(Ordering::Acquire)
        {
            api.prevent_close();
        }
    });

    ensure!(
        app.run_return(|_, _| {}) == 0,
        "Rewind setup closed unexpectedly"
    );
    let choice = *state
        .decision
        .lock()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(choice)
}

// Keep uninstall available if the WebView2 runtime itself has been removed.
fn native_dialog(screen: Screen<'_>, locale: Locale, title: &str) -> Result<Option<bool>> {
    let (detail, action, checkbox) = match screen {
        Screen::Install { directory, .. } => (
            format!(
                "{}\n{}",
                locale.text("Папка установки"),
                directory.display()
            ),
            "Установить",
            "",
        ),
        Screen::Remove => (
            locale
                .text("Rewind закроется. Клипы останутся на диске.")
                .into_owned(),
            "Удалить",
            "Удалить пользовательские настройки",
        ),
        Screen::Removed => (
            locale
                .text("Сохранённые клипы остались на диске.")
                .into_owned(),
            "",
            "",
        ),
        Screen::RemoveFailed { detail } => (detail.to_owned(), "", ""),
    };
    let title = HSTRING::from(title);
    let detail = HSTRING::from(detail);
    let action = HSTRING::from(locale.text(action).as_ref());
    let checkbox = HSTRING::from(locale.text(checkbox).as_ref());
    let button = TASKDIALOG_BUTTON {
        nButtonID: 100,
        pszButtonText: PCWSTR(action.as_ptr()),
    };
    let config = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        dwCommonButtons: if action.is_empty() {
            TDCBF_OK_BUTTON
        } else {
            TDCBF_CANCEL_BUTTON
        },
        pszWindowTitle: w!("Rewind"),
        pszMainInstruction: PCWSTR(title.as_ptr()),
        pszContent: PCWSTR(detail.as_ptr()),
        cButtons: u32::from(!action.is_empty()),
        pButtons: &button,
        pszVerificationText: if checkbox.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(checkbox.as_ptr())
        },
        ..Default::default()
    };
    let mut clicked = 0;
    let mut checked = BOOL::default();
    unsafe { TaskDialogIndirect(&config, Some(&mut clicked), None, Some(&mut checked))? };
    Ok((clicked == button.nButtonID).then_some(checked.as_bool()))
}
