import { localize, t } from "./i18n.js";

const $ = (id) => document.getElementById(id);
const confirm = $("setup-confirm");
const cancel = $("setup-cancel");
const browse = $("setup-browse");
const error = $("setup-error");
const settings = $("delete-settings");
const launch = $("launch-rewind");
const closeButton = document.querySelector('[data-window="close"]');
const dialog = window.__TAURI__.window.getCurrentWindow();
const { invoke, Channel } = window.__TAURI__.core;
const stages = {
  prepare: "Подготовка к установке",
  extract: "Распаковка файлов",
  profile: "Перенос настроек",
  register: "Настройка Rewind",
  done: "Установка завершена",
};
let mode;
let busy = false;
let selectedParent = null;

export function render({ screen, locale, version }) {
  localize(locale);
  mode = screen.mode;
  const installer = mode === "install";
  const removing = mode === "remove";
  const removed = mode === "removed";
  const failed = mode === "remove_failed";
  $("setup-title").textContent = t(installer ? "Установка Rewind" : removing ? "Удаление Rewind" : failed ? "Не удалось удалить Rewind" : "Rewind удалён");
  $("setup-version").textContent = "v" + version;
  $("setup-directory").hidden = !installer;
  if (installer) $("setup-path").value = screen.directory;
  browse.hidden = !screen.choose_directory;
  $("setup-detail").hidden = installer;
  $("setup-detail").textContent = failed ? screen.detail : t(removing ? "Rewind закроется. Клипы останутся на диске." : "Сохранённые клипы остались на диске.");
  $("setup-settings").hidden = !removing;
  $("setup-launch").hidden = true;
  $("setup-progress").hidden = true;
  error.hidden = true;
  settings.checked = false;
  cancel.hidden = removed || failed;
  confirm.textContent = t(installer ? "Установить" : removing ? "Удалить" : "Закрыть");
  confirm.toggleAttribute("data-remove", removing);
  confirm.disabled = false;
}

function close() {
  if (!busy) return dialog.close();
}

function reportError(message) {
  error.textContent = String(message);
  error.hidden = false;
}

function progress({ stage, percent }) {
  $("install-percent").textContent = percent + "%";
  $("install-stage").textContent = t(stages[stage]);
  $("install-progress").value = percent;
}

async function install() {
  busy = true;
  closeButton.disabled = true;
  cancel.hidden = true;
  confirm.hidden = true;
  $("setup-directory").hidden = true;
  $("setup-progress").hidden = false;
  error.hidden = true;
  progress({ stage: "prepare", percent: 0 });
  try {
    const channel = new Channel();
    channel.onmessage = progress;
    await invoke("setup_install", { parent: selectedParent, progress: channel });
    mode = "installed";
    $("setup-title").textContent = t("Установка завершена");
    $("setup-progress").hidden = true;
    $("setup-launch").hidden = false;
    confirm.textContent = t("Завершить");
  } catch (problem) {
    $("setup-progress").hidden = true;
    $("setup-directory").hidden = false;
    cancel.hidden = false;
    reportError(problem);
  } finally {
    busy = false;
    closeButton.disabled = false;
    confirm.hidden = false;
    confirm.disabled = false;
    if (mode === "installed") confirm.focus();
  }
}

browse.addEventListener("click", async () => {
  browse.disabled = true;
  try {
    const parent = await invoke("browse_path", {
      kind: "output",
      current: $("setup-path").value.replace(/[\\/]Rewind$/i, "") + "\\",
    });
    if (parent) {
      selectedParent = parent;
      $("setup-path").value = parent.replace(/[\\/]+$/, "") + "\\Rewind";
      error.hidden = true;
    }
  } catch (problem) {
    reportError(problem);
  } finally {
    browse.disabled = false;
  }
});
closeButton.addEventListener("click", close);
cancel.addEventListener("click", close);
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") close();
});
$("setup-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  if (busy) return;
  confirm.disabled = true;
  try {
    if (mode === "install") await install();
    else if (mode === "removed" || mode === "remove_failed") await close();
    else await invoke("setup_confirm", { selected: mode === "remove" ? settings.checked : launch.checked });
  } catch (error) {
    reportError(error);
    confirm.disabled = false;
  }
});

render(window.rewindSetup);
