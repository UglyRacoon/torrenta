import { requireEngineApi } from "../api/engine";
import type {
  AddOptions,
  AssociationDto,
  ContentLayout,
  EncryptionMode,
  SettingsDto,
  TorrentPreview,
  TorrentSource,
  UpdateProgressDto,
  UpdateStateDto,
} from "../api/types";
import { SPEED_STEPS } from "../api/types";
import { fmtBytes, basename } from "../lib/format";
import { torrentFolderName } from "../lib/paths";
import { h, messageOf, setAttr, setText, toggleClass } from "../lib/dom";
import { icon } from "../lib/icons";
import { createSelect, type SelectOption } from "./select";

export interface AddRequest {
  /** Готовый источник (файл/магнит); `null` — диалог начинается с выбора источника. */
  source: TorrentSource | null;
  /** Каталог в поле: последний использованный или каталог по умолчанию. */
  savePath: string;
  /** История каталогов из настроек, последний — первым. */
  history: string[];
  /** Сколько путей помнить (0 — история выключена). */
  historyLength: number;
  /** Раскладка файлов по умолчанию из настроек. */
  contentLayout: ContentLayout;
  /** Подставлять последний каталог вместо каталога по умолчанию. */
  rememberLastSavePath: boolean;
}

export interface AddHandlers {
  /** Попросить движок разобрать источник: имя, размер, хеш, список файлов. */
  onPreview(source: TorrentSource): Promise<TorrentPreview>;
  /** Добавить торрент. `files === null` — скачать целиком. */
  onAdd(source: TorrentSource, options: AddOptions): Promise<void>;
  /** Диалог выбора .torrent на диске. */
  onPickSource(): Promise<TorrentSource | null>;
  /** Диалог выбора каталога загрузки. */
  onBrowseDir(): Promise<string | null>;
}

export interface SettingsHandlers {
  onSave(settings: SettingsDto): Promise<void>;
  onBrowseDir(): Promise<string | null>;
  /** Диалог выбора папки наблюдения (1.5); null — пользователь отменил. */
  onPickWatchDir(): Promise<string | null>;
}

/** Действия окна «Обновление Torrenta». */
export interface UpdateHandlers {
  /** Скачать и установить; промис завершается, когда приложение закрывается. */
  onInstall(): Promise<void>;
  /** Открыть страницу релиза в браузере. */
  onOpenPage(url: string): void;
  /** Подписка на прогресс скачивания; возвращает функцию отписки. */
  subscribeProgress(listener: (progress: UpdateProgressDto) => void): Promise<() => void>;
}

export interface ModalHost {
  isOpen(): boolean;
  closeAll(): void;
  openAdd(request: AddRequest, handlers: AddHandlers): void;
  openSettings(settings: SettingsDto, handlers: SettingsHandlers): void;
  /** Редактор трекеров торрента (1.7): список URL, добавление, удаление, сохранение. */
  openTrackerEditor(id: number): void;
  /** Окно обновления (1.9): что нового, размер и установка с прогрессом. */
  openUpdate(state: UpdateStateDto, handlers: UpdateHandlers): void;
  confirmRemove(name: string, onConfirm: (deleteFiles: boolean) => Promise<void>): void;
}

interface ModalHandle {
  scrim: HTMLElement;
  dialog: HTMLElement;
  body: HTMLElement;
  footer: HTMLElement;
  close(): void;
  setBusy(busy: boolean): void;
  /** Очистка внешних виджетов (например, всплывающих списков) при закрытии. */
  onClose(cleanup: () => void): void;
}

interface StackEntry {
  handle: ModalHandle;
  restore: HTMLElement | null;
  busy: boolean;
}

const FOCUSABLE =
  'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

function focusables(dialog: HTMLElement): HTMLElement[] {
  return Array.from(dialog.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
    (node) => !node.hidden && node.offsetParent !== null,
  );
}

/** 1 файл / 2 файла / 5 файлов. */
function filesWord(count: number): string {
  const tail = count % 100;
  if (tail >= 11 && tail <= 14) {
    return "файлов";
  }
  switch (count % 10) {
    case 1:
      return "файл";
    case 2:
    case 3:
    case 4:
      return "файла";
    default:
      return "файлов";
  }
}

/** Подпись источника, когда превью получить не удалось. */
function sourceLabel(source: TorrentSource): string {
  if (source.kind === "path") {
    return basename(source.path);
  }
  const match = /[?&]dn=([^&]+)/i.exec(source.link);
  if (match?.[1]) {
    try {
      return decodeURIComponent(match[1].replace(/\+/g, " "));
    } catch {
      return match[1];
    }
  }
  return "Magnet-ссылка";
}

/** Пресеты лимита скорости + сохранённое значение, если оно не из пресетов. */
function limitOptions(current: number): SelectOption[] {
  const presets: SelectOption[] = SPEED_STEPS.map((kib) => ({
    value: String(kib),
    label: kib === 0 ? "Без ограничения" : `${kib} КиБ/с`,
  }));
  if (!SPEED_STEPS.includes(current)) {
    presets.push({ value: String(current), label: `${current} КиБ/с` });
  }
  return presets;
}

/**
 * Минуты от полуночи → значение для `input type="time"`, всегда «ЧЧ:ММ» (1.7).
 * Лишние сутки отбрасываем — как ядро.
 */
function minutesToTime(minutes: number): string {
  const total = ((Math.round(Number(minutes) || 0) % 1440) + 1440) % 1440;
  const hours = Math.floor(total / 60);
  const mins = total % 60;
  return `${String(hours).padStart(2, "0")}:${String(mins).padStart(2, "0")}`;
}

/** Значение `input type="time"` → минуты от полуночи; пусто или мусор → NaN (1.7). */
function timeToMinutes(value: string): number {
  const match = /^(\d{1,2}):(\d{2})/.exec(value.trim());
  if (!match) {
    return Number.NaN;
  }
  const hours = Number(match[1]);
  const mins = Number(match[2]);
  if (hours < 0 || hours > 23 || mins < 0 || mins > 59) {
    return Number.NaN;
  }
  return hours * 60 + mins;
}

/** Максимум лимита скорости из настроек: 1 ГиБ/с — столько же принимает ядро (1.7). */
const MAX_LIMIT_KIB = 1_048_576;

/** Схемы адресов трекеров, которые принимает ядро (1.7). */
const TRACKER_PREFIXES = ["http://", "https://", "udp://"];

/** Больше 100 трекеров ядро не принимает (1.7). */
const MAX_TRACKERS = 100;

/**
 * Проверка строки прокси (1.6): пусто — прокси выключен, иначе нужен
 * адрес вида socks5://host:port или http(s)://host:port. `null` — значение корректно.
 */
function proxyProblem(raw: string): string | null {
  const value = raw.trim();
  if (value === "") {
    return null;
  }
  if (!/^(socks5|https?):\/\//i.test(value)) {
    return "Прокси: адрес начинается с socks5://, http:// или https://";
  }
  if (/\s/.test(value)) {
    return "Прокси: в адресе не должно быть пробелов";
  }
  const authority = (value.replace(/^[a-z0-9+.-]+:\/\//i, "").split("/")[0] ?? "").trim();
  // Логин и пароль отделяются от хоста последней «собакой»: socks5://user:pass@host:port.
  const hostPort = authority.slice(authority.lastIndexOf("@") + 1);
  const portMatch = /:(\d{1,5})$/.exec(hostPort);
  if (!portMatch || portMatch.index === 0) {
    return "Прокси: укажите хост и порт, например socks5://127.0.0.1:1080";
  }
  const portNumber = Number(portMatch[1]);
  if (portNumber < 1 || portNumber > 65535) {
    return "Прокси: порт — целое число от 1 до 65535";
  }
  return null;
}

export function createModalHost(root: HTMLElement): ModalHost {
  const stack: StackEntry[] = [];

  document.addEventListener("keydown", (event) => {
    const top = stack[stack.length - 1];
    if (!top) {
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      // (1.7) Соседние обработчики на том же узле `document` не гасятся
      // `stopPropagation`, из-за чего Escape закрывал ещё и панель деталей.
      event.stopImmediatePropagation();
      if (!top.busy) {
        top.handle.close();
      }
      return;
    }
    if (event.key !== "Tab") {
      return;
    }
    const nodes = focusables(top.handle.dialog);
    if (nodes.length === 0) {
      event.preventDefault();
      return;
    }
    const first = nodes[0];
    const last = nodes[nodes.length - 1];
    const active = document.activeElement;
    if (!top.handle.dialog.contains(active)) {
      event.preventDefault();
      first.focus();
      return;
    }
    if (event.shiftKey && active === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && active === last) {
      event.preventDefault();
      first.focus();
    }
  });

  function openRoot(options: { title: string; className: string }): ModalHandle {
    const headingId = `modal-title-${Math.random().toString(36).slice(2, 8)}`;
    const title = h("h2", { class: "modal__title", text: options.title, attrs: { id: headingId } });
    const closeButton = h("button", {
      class: "icon-btn icon-btn--sm modal__close",
      attrs: { type: "button", "aria-label": "Закрыть диалог" },
    });
    closeButton.append(icon("close", 16));
    const body = h("div", { class: "modal__body" });
    const footer = h("footer", { class: "modal__foot" });
    const dialog = h(
      "div",
      {
        class: `modal ${options.className}`,
        attrs: {
          role: "dialog",
          "aria-modal": "true",
          "aria-labelledby": headingId,
          tabindex: "-1",
        },
      },
      h("header", { class: "modal__head" }, title, closeButton),
      body,
      footer,
    );
    const scrim = h("div", { class: "modal-scrim" }, dialog);

    const entry: StackEntry = { handle: null as unknown as ModalHandle, restore: null, busy: false };
    const cleanups: (() => void)[] = [];
    let closed = false;
    const modal: ModalHandle = {
      scrim,
      dialog,
      body,
      footer,
      close() {
        const index = stack.indexOf(entry);
        if (index < 0 || closed) {
          return;
        }
        closed = true;
        stack.splice(index, 1);
        for (const cleanup of cleanups) {
          cleanup();
        }
        scrim.remove();
        if (stack.length === 0) {
          document.documentElement.classList.remove("is-locked");
        }
        const restore = entry.restore;
        if (restore && restore.isConnected) {
          restore.focus();
        }
      },
      setBusy(busy: boolean) {
        entry.busy = busy;
        dialog.classList.toggle("is-busy", busy);
        setAttr(closeButton, "aria-disabled", busy ? "true" : "false");
        closeButton.disabled = busy;
      },
      onClose(cleanup: () => void) {
        cleanups.push(cleanup);
      },
    };
    entry.handle = modal;
    entry.restore = document.activeElement instanceof HTMLElement ? document.activeElement : null;

    closeButton.addEventListener("click", () => {
      if (!entry.busy) {
        modal.close();
      }
    });
    scrim.addEventListener("mousedown", (event) => {
      if (event.target === scrim && !entry.busy) {
        modal.close();
      }
    });

    root.append(scrim);
    stack.push(entry);
    document.documentElement.classList.add("is-locked");
    dialog.focus();
    return modal;
  }

  function focusFirst(modal: ModalHandle, selector?: string): void {
    const target = selector ? modal.dialog.querySelector<HTMLElement>(selector) : null;
    const node = target ?? focusables(modal.dialog)[0] ?? modal.dialog;
    node.focus();
    if (node instanceof HTMLInputElement || node instanceof HTMLTextAreaElement) {
      node.select();
    }
  }

  function button(text: string, className: string, type: "button" | "submit" = "button"): HTMLButtonElement {
    return h("button", { class: `btn ${className}`, text, attrs: { type } });
  }

  function field(label: string, control: HTMLElement): HTMLElement {
    return h("label", { class: "field" }, h("span", { class: "field__label", text: label }), control);
  }

  function fieldBlock(label: string, control: HTMLElement): HTMLElement {
    return h("div", { class: "field" }, h("span", { class: "field__label", text: label }), control);
  }

  function numberInput(value: number, attrs: Record<string, string>): HTMLInputElement {
    return h("input", {
      class: "input num",
      attrs: { type: "number", inputmode: "numeric", value: String(value), ...attrs },
    });
  }

  function checkboxRow(titleText: string, hintText: string, checked: boolean): {
    row: HTMLElement;
    input: HTMLInputElement;
  } {
    const input = h("input", { class: "checkbox__input", attrs: { type: "checkbox" } });
    input.checked = checked;
    const row = h(
      "label",
      { class: "checkbox" },
      input,
      h("span", { class: "checkbox__box" }, icon("check", 12)),
      h(
        "span",
        { class: "checkbox__text" },
        h("span", { class: "checkbox__title", text: titleText }),
        h("span", { class: "checkbox__hint", text: hintText }),
      ),
    );
    return { row, input };
  }

  function formError(): HTMLElement {
    return h("p", { class: "form-error", attrs: { role: "alert", hidden: "" } });
  }

  function showError(node: HTMLElement, message: string | null): void {
    node.hidden = message === null;
    setText(node, message ?? "");
  }

  function run(
    modal: ModalHandle,
    buttonEl: HTMLButtonElement,
    errorEl: HTMLElement,
    action: () => Promise<void>,
  ): void {
    showError(errorEl, null);
    modal.setBusy(true);
    buttonEl.disabled = true;
    void action()
      .then(() => modal.close())
      .catch((reason: unknown) => {
        showError(errorEl, messageOf(reason));
        modal.setBusy(false);
      })
      .finally(() => {
        buttonEl.disabled = false;
      });
  }

  function openAdd(request: AddRequest, handlers: AddHandlers): void {
    closeAll();
    const modal = openRoot({ title: "Добавить торрент", className: "modal--add" });

    let source = request.source;
    let preview: TorrentPreview | null = null;
    let token = 0;
    let submitBtn: HTMLButtonElement | null = null;
    const selected = new Set<number>();

    const errorEl = formError();

    // --- Каталог загрузки и раскладка файлов (1.10) ---
    //
    // Как в qBittorrent: поле «Папка загрузки» — это базовый каталог, в который
    // попадают файлы, а куда именно внутри него, решает раскладка («как в
    // раздаче», «создавать папку», «без папки»). История хранит базовые
    // каталоги из настроек: последний — первым, повтор перемещает запись в
    // начало, а не создаёт дубль (`AddNewTorrentDialog::updatePathHistory`).
    let saveDir = request.savePath;
    let layout: ContentLayout = request.contentLayout;
    const rememberLast = request.rememberLastSavePath;
    let historyDirs = request.history.slice();
    let hideRecentTimer = 0;

    const dirInput = h("input", {
      class: "input",
      attrs: {
        type: "text",
        value: saveDir,
        spellcheck: "false",
        autocomplete: "off",
        "aria-label": "Папка загрузки",
        "aria-autocomplete": "list",
      },
    });
    const recentList = h("ul", {
      class: "combo__list",
      attrs: { role: "listbox", "aria-label": "Недавние папки загрузки" },
    });
    recentList.hidden = true;
    const combo = h("div", { class: "combo" }, dirInput, recentList);

    function hideRecent(): void {
      recentList.hidden = true;
    }

    function chooseDir(dir: string): void {
      saveDir = dir;
      dirInput.value = dir;
      hideRecent();
      updateHint();
      showError(errorEl, null);
    }

    function showRecent(): void {
      window.clearTimeout(hideRecentTimer);
      recentList.replaceChildren();
      if (historyDirs.length === 0) {
        hideRecent();
        return;
      }
      for (const dir of historyDirs) {
        const item = h(
          "li",
          { class: "combo__item", attrs: { role: "option", tabindex: "-1" } },
          h("span", { class: "combo__path", text: dir }),
        );
        // Не даём полю потерять фокус до выбора: иначе список закроется раньше
        // клика (mousedown по умолчанию переводит фокус).
        item.addEventListener("mousedown", (event) => event.preventDefault());
        item.addEventListener("click", () => chooseDir(dir));
        item.addEventListener("keydown", (event) => {
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            chooseDir(dir);
          }
        });
        recentList.append(item);
      }
      recentList.hidden = false;
    }

    dirInput.addEventListener("input", () => {
      saveDir = dirInput.value;
      updateHint();
      showError(errorEl, null);
    });
    dirInput.addEventListener("focus", () => showRecent());
    dirInput.addEventListener("click", () => showRecent());
    dirInput.addEventListener("blur", () => {
      // Небольшая задержка: клик по пункту списка должен успеть сработать.
      hideRecentTimer = window.setTimeout(hideRecent, 120);
    });
    dirInput.addEventListener("keydown", (event) => {
      if (event.key === "ArrowDown" && !recentList.hidden) {
        event.preventDefault();
        const first = recentList.querySelector<HTMLElement>(".combo__item");
        first?.focus();
      } else if (event.key === "Escape") {
        hideRecent();
      }
    });
    recentList.addEventListener("keydown", (event) => {
      const items = Array.from(recentList.querySelectorAll<HTMLElement>(".combo__item"));
      const index = items.indexOf(document.activeElement as HTMLElement);
      if (event.key === "ArrowDown" || event.key === "ArrowUp") {
        event.preventDefault();
        const delta = event.key === "ArrowDown" ? 1 : -1;
        const next = (index + delta + items.length) % items.length;
        items[next]?.focus();
      } else if (event.key === "Escape") {
        event.preventDefault();
        hideRecent();
        dirInput.focus();
      } else if (event.key === "Enter") {
        event.preventDefault();
        (document.activeElement as HTMLElement | null)?.click();
      }
    });

    const browseBtn = button("Обзор…", "btn--ghost field__button");
    browseBtn.addEventListener("click", () => {
      dirInput.disabled = true;
      void handlers
        .onBrowseDir()
        .then((picked) => {
          if (picked) {
            chooseDir(picked);
          }
        })
        .catch((reason: unknown) => showError(errorEl, messageOf(reason)))
        .finally(() => {
          dirInput.disabled = false;
        });
    });
    const dirRow = h("div", { class: "field__row" }, combo, browseBtn);

    // Раскладка файлов — тот же выбор, что в qBittorrent: «Original»,
    // «Subfolder», «NoSubfolder». Значение по умолчанию приходит из настроек.
    const layoutSelect = createSelect({
      label: "Раскладка файлов",
      options: [
        { value: "original", label: "Как в раздаче" },
        { value: "subfolder", label: "Создавать папку" },
        { value: "no_subfolder", label: "Без папки" },
      ],
      value: layout,
      onChange: (value) => {
        layout = value as ContentLayout;
        updateHint();
      },
      className: "select--field",
    });
    modal.onClose(() => layoutSelect.destroy());

    // «Запоминать последний путь» теперь живёт только в настройках: в диалоге
    // добавления эта галочка сбивала с толку (запрос 1.9).

    /** Добавляет каталог в историю: повтор поднимает запись наверх (1.10). */
    function rememberDir(dirs: string[], dir: string, limit: number): string[] {
      if (dir === "" || limit === 0) {
        return dirs;
      }
      const lowered = dir.toLowerCase();
      const next = dirs.filter((entry) => entry.toLowerCase() !== lowered);
      next.unshift(dir);
      return next.slice(0, limit);
    }

    /** Имя файла без последнего расширения. */
    function stemOf(name: string): string {
      const dot = name.lastIndexOf(".");
      return dot > 0 ? name.slice(0, dot) : name;
    }

    /** Что произойдёт с файлами при текущей раскладке — человеческим языком. */
    function hintText(): string {
      const name = preview?.name?.trim() ?? "";
      const files = preview?.files.length ?? 0;
      if (name === "" || files === 0) {
        return "Файлы попадут в выбранный каталог; папку раздачи добавит движок.";
      }
      if (layout === "no_subfolder") {
        return "Файлы лягут прямо в каталог загрузки, без корневой папки.";
      }
      if (layout === "subfolder" || files > 1) {
        const folderName = layout === "subfolder" && files === 1 ? stemOf(name) : name;
        return `Файлы попадут в папку «${torrentFolderName(folderName)}» внутри каталога загрузки.`;
      }
      return "Один файл ляжет прямо в каталог загрузки.";
    }

    const hintEl = h("span", { class: "field__hint" });
    function updateHint(): void {
      setText(hintEl, hintText());
    }
    updateHint();

    const folderField = (): HTMLElement =>
      h(
        "div",
        { class: "add-path" },
        h(
          "div",
          { class: "field" },
          h("span", { class: "field__label", text: "Папка загрузки" }),
          dirRow,
          hintEl,
        ),
        h(
          "div",
          { class: "field" },
          h("span", { class: "field__label", text: "Раскладка файлов" }),
          layoutSelect.element,
        ),
      );

    function setFooter(...nodes: HTMLElement[]): void {
      modal.footer.replaceChildren(...nodes);
    }

    function cancelButton(): HTMLButtonElement {
      const cancel = button("Отмена", "btn--ghost");
      cancel.addEventListener("click", () => {
        if (!modal.dialog.classList.contains("is-busy")) {
          modal.close();
        }
      });
      return cancel;
    }

    function fit(): void {
      showError(errorEl, null);
      modal.body.scrollTop = 0;
    }

    // --- Состояние 1: выбор источника (диалог открыт кнопкой «Добавить») ---
    function renderChooser(): void {
      preview = null;
      submitBtn = null;
      fit();
      const dropzone = h("div", {
        class: "dropzone",
        attrs: { role: "button", tabindex: "0", "aria-label": "Выбрать .torrent файл" },
      });
      dropzone.append(
        h("span", { class: "dropzone__icon" }, icon("upload", 22)),
        h("p", { class: "dropzone__title", text: "Перетащите .torrent в окно" }),
        h("p", { class: "dropzone__hint", text: "или выберите файл на диске" }),
      );
      const pickButton = button("Выбрать файл…", "btn--ghost dropzone__button");
      dropzone.append(pickButton);

      const textarea = h("textarea", {
        class: "input input--area",
        attrs: {
          rows: "2",
          placeholder: "magnet:?xt=urn:btih:…",
          "aria-label": "Magnet-ссылка",
          spellcheck: "false",
          autocomplete: "off",
        },
      });

      const pick = (): void => {
        void handlers
          .onPickSource()
          .then((picked) => {
            if (picked) {
              resolve(picked);
            }
          })
          .catch((reason: unknown) => showError(errorEl, messageOf(reason)));
      };

      const submitMagnet = (): void => {
        const value = textarea.value.trim();
        if (value === "") {
          showError(errorEl, "Вставьте magnet-ссылку или выберите файл");
          textarea.focus();
          return;
        }
        if (!/^magnet:\?/i.test(value)) {
          showError(errorEl, "Ссылка должна начинаться с magnet:?");
          textarea.focus();
          return;
        }
        resolve({ kind: "magnet", link: value });
      };

      dropzone.addEventListener("click", (event) => {
        if (event.target instanceof HTMLElement && event.target.closest("button")) {
          return;
        }
        pick();
      });
      pickButton.addEventListener("click", (event) => {
        event.stopPropagation();
        pick();
      });
      dropzone.addEventListener("keydown", (event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          pick();
        }
      });
      textarea.addEventListener("input", () => showError(errorEl, null));
      textarea.addEventListener("keydown", (event) => {
        if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
          event.preventDefault();
          submitMagnet();
        }
      });

      const magnetButton = button("Получить превью", "btn--primary");
      magnetButton.addEventListener("click", submitMagnet);

      modal.body.replaceChildren(
        h(
          "div",
          { class: "add-form" },
          dropzone,
          h("div", { class: "modal__divider" }, h("span", { text: "или" })),
          field("Magnet-ссылка", textarea),
        ),
        magnetButton,
        errorEl,
        h("p", { class: "modal__hint", text: "Esc — закрыть диалог" }),
      );
      setFooter(cancelButton());
      focusFirst(modal, "textarea");
    }

    // --- Состояние 2: получение метаданных ---
    function renderLoading(): void {
      fit();
      const hint =
        source?.kind === "magnet"
          ? "Ожидание метаданных от пиров может занять до 25 секунд."
          : "Читаем .torrent-файл.";
      modal.body.replaceChildren(
        h(
          "div",
          { class: "preview-loading", attrs: { role: "status", "aria-live": "polite" } },
          h("span", { class: "spinner", attrs: { "aria-hidden": "true" } }),
          h("p", { class: "preview-loading__title", text: "Получаем список файлов…" }),
          h("p", { class: "preview-loading__hint", text: hint }),
          source ? h("p", { class: "preview-loading__source", text: sourceLabel(source) }) : null,
        ),
        errorEl,
      );
      setFooter(cancelButton());
      submitBtn = null;
    }

    // --- Состояние 3: превью с выбором файлов ---
    function renderPreview(): void {
      if (!preview) {
        return;
      }
      fit();
      // Название и число файлов известны только теперь: подсказка про папку
      // раздачи зависит от раскладки и становится точной.
      updateHint();
      selected.clear();
      for (const file of preview.files) {
        selected.add(file.index);
      }

      const summary = h("p", { class: "preview__summary num" });
      const download = button("Скачать", "btn--primary");
      submitBtn = download;
      download.addEventListener("click", () => {
        downloadSelected(false);
      });

      const list = h("div", { class: "preview__files", attrs: { role: "group", "aria-label": "Файлы торрента" } });
      const checks = new Map<number, HTMLInputElement>();

      function refresh(): void {
        const total = preview?.total_bytes ?? 0;
        let count = 0;
        let bytes = 0;
        for (const file of preview?.files ?? []) {
          if (selected.has(file.index)) {
            count += 1;
            bytes += file.length;
          }
        }
        setText(
          summary,
          `Выбрано ${count} ${filesWord(count)} · ${fmtBytes(bytes)} из ${fmtBytes(total)}`,
        );
        download.disabled = count === 0 || total === 0;
        showError(errorEl, null);
      }

      for (const file of preview.files) {
        const input = h("input", {
          class: "checkbox__input",
          attrs: { type: "checkbox", "aria-label": file.path },
        });
        input.checked = selected.has(file.index);
        checks.set(file.index, input);
        input.addEventListener("change", () => {
          if (input.checked) {
            selected.add(file.index);
          } else {
            selected.delete(file.index);
          }
          refresh();
        });
        const row = h(
          "label",
          { class: "file-check", attrs: { title: file.path } },
          input,
          h("span", { class: "checkbox__box" }, icon("check", 12)),
          h("span", { class: "file-check__name", text: file.path }),
          h("span", { class: "file-check__size num", text: fmtBytes(file.length) }),
        );
        list.append(row);
      }

      const selectAll = button("Выбрать все", "btn--ghost btn--xs");
      const selectNone = button("Снять все", "btn--ghost btn--xs");
      selectAll.addEventListener("click", () => {
        for (const file of preview?.files ?? []) {
          selected.add(file.index);
          const input = checks.get(file.index);
          if (input) {
            input.checked = true;
          }
        }
        refresh();
      });
      selectNone.addEventListener("click", () => {
        selected.clear();
        for (const input of checks.values()) {
          input.checked = false;
        }
        refresh();
      });

      const head = h(
        "div",
        { class: "preview__head" },
        h("h3", { class: "preview__name", text: preview.name, attrs: { title: preview.name } }),
        h(
          "p",
          { class: "preview__facts num" },
          h("span", { text: fmtBytes(preview.total_bytes) }),
          h("span", { class: "preview__dot", attrs: { "aria-hidden": "true" }, text: "·" }),
          h("span", {
            text: `${preview.files.length} ${filesWord(preview.files.length)}`,
          }),
          h("span", { class: "preview__dot", attrs: { "aria-hidden": "true" }, text: "·" }),
          h(
            "span",
            {
              class: "preview__hash",
              text: `#${preview.info_hash.slice(0, 12)}`,
              attrs: { title: `info hash: ${preview.info_hash}` },
            },
          ),
        ),
      );

      const filesHead = h(
        "div",
        { class: "preview__files-head" },
        h("span", { class: "preview__files-title", text: "Файлы" }),
        h("span", { class: "preview__bulk" }, selectAll, selectNone),
      );

      modal.body.replaceChildren(
        h(
          "div",
          { class: "preview" },
          head,
          folderField(),
          filesHead,
          list,
          summary,
        ),
        errorEl,
      );

      setFooter(cancelButton(), download);
      refresh();
      download.focus();
    }

    // --- Состояние 4: метаданные не получены, но скачать целиком можно ---
    function renderFallback(reason: string): void {
      fit();
      // Метаданных нет — имени раздачи тоже нет, поэтому папку не придумываем.
      updateHint();
      submitBtn = null;
      const download = button("Скачать всё равно", "btn--primary");
      const retry = button("Повторить", "btn--ghost");
      download.addEventListener("click", () => {
        downloadSelected(true);
      });
      retry.addEventListener("click", () => {
        if (source) {
          resolve(source);
        }
      });
      modal.body.replaceChildren(
        h(
          "div",
          { class: "preview preview--fallback" },
          h("span", { class: "preview__warn" }, icon("alert", 16), h("span", { text: reason })),
          source
            ? h("h3", {
                class: "preview__name",
                text: sourceLabel(source),
                attrs: { title: sourceLabel(source) },
              })
            : null,
          h("p", {
            class: "preview__note",
            text: "Список файлов появится позже — торрент начнёт загрузку целиком.",
          }),
          folderField(),
        ),
        errorEl,
      );
      setFooter(cancelButton(), retry, download);
      submitBtn = download;
      download.focus();
    }

    function resolve(next: TorrentSource): void {
      source = next;
      token += 1;
      const my = token;
      preview = null;
      showError(errorEl, null);
      renderLoading();
      void handlers
        .onPreview(next)
        .then((result) => {
          if (my !== token) {
            return;
          }
          preview = result;
          renderPreview();
        })
        .catch((reason: unknown) => {
          if (my !== token) {
            return;
          }
          preview = null;
          renderFallback(messageOf(reason));
        });
    }

    function downloadSelected(all: boolean): void {
      if (!source) {
        return;
      }
      let files: number[] | null = null;
      if (!all) {
        if (selected.size === 0) {
          showError(errorEl, "Выберите хотя бы один файл");
          return;
        }
        files = Array.from(selected).sort((left, right) => left - right);
      }
      const trimmed = saveDir.trim();
      const options: AddOptions = {
        savePath: trimmed === "" ? null : trimmed,
        files,
        contentLayout: layout,
        rememberLastSavePath: rememberLast,
      };
      const submit = submitBtn;
      if (!submit) {
        return;
      }
      run(modal, submit, errorEl, () =>
        handlers.onAdd(source as TorrentSource, options).then(() => {
          // Настройки (история и флаг «запоминать путь») обновляет движок при
          // добавлении; здесь список правим только для этого же окна — если
          // пользователь откроет его повторно, история будет актуальной.
          historyDirs = rememberDir(historyDirs, trimmed, request.historyLength);
        }),
      );
    }

    // Enter — скачать (контракт 4.1), когда фокус не в поле ввода.
    modal.dialog.addEventListener("keydown", (event) => {
      if (event.key !== "Enter") {
        return;
      }
      if (event.ctrlKey || event.metaKey) {
        event.preventDefault();
        submitBtn?.click();
        return;
      }
      const target = event.target;
      if (
        target instanceof HTMLElement &&
        target.closest("textarea, input, select, a, .select")
      ) {
        return;
      }
      if (submitBtn && !submitBtn.disabled) {
        event.preventDefault();
        submitBtn.click();
      }
    });

    if (source) {
      resolve(source);
    } else {
      renderChooser();
    }
  }

  function openSettings(settings: SettingsDto, handlers: SettingsHandlers): void {
    closeAll();
    const modal = openRoot({ title: "Настройки", className: "modal--settings" });
    const selects: { destroy(): void }[] = [];

    const dirInput = h("input", {
      class: "input",
      attrs: { type: "text", value: settings.download_dir, spellcheck: "false", autocomplete: "off" },
    });
    const browse = button("Обзор…", "btn--ghost field__button");
    const dirRow = h("div", { class: "field__row" }, dirInput, browse);
    const dirField = h(
      "div",
      { class: "field" },
      h("span", { class: "field__label", text: "Каталог загрузки" }),
      dirRow,
    );

    // 1.5: папка наблюдения — путь выбирается только диалогом, вручную не правится.
    let watchDir = settings.watch_dir ?? "";
    const watchInput = h("input", {
      class: "input",
      attrs: {
        type: "text",
        value: watchDir,
        placeholder: "Не выбрана",
        spellcheck: "false",
        autocomplete: "off",
        readonly: true,
      },
    });
    const watchPick = button("Выбрать…", "btn--ghost field__button");
    const watchClear = button("Очистить", "btn--ghost field__button");
    const watchRow = h("div", { class: "field__row" }, watchInput, watchPick, watchClear);
    const watchField = h(
      "div",
      { class: "field" },
      h("span", { class: "field__label", text: "Папка наблюдения" }),
      watchRow,
      h("p", {
        class: "field__hint",
        text: "Новые .torrent из этой папки добавляются автоматически.",
      }),
    );

    let downLimit = settings.download_limit_kib;
    let upLimit = settings.upload_limit_kib;
    const downSelect = createSelect({
      label: "Ограничение приёма",
      options: limitOptions(downLimit),
      value: String(downLimit),
      onChange: (value) => {
        downLimit = Number(value);
        showError(errorEl, null);
      },
    });
    const upSelect = createSelect({
      label: "Ограничение отдачи",
      options: limitOptions(upLimit),
      value: String(upLimit),
      onChange: (value) => {
        upLimit = Number(value);
        showError(errorEl, null);
      },
    });
    selects.push(downSelect, upSelect);

    const port = numberInput(settings.listen_port, { min: "0", max: "65535", step: "1" });
    const maxPeers = numberInput(settings.max_peers, { min: "1", max: "500", step: "1" });

    // 1.7: расписание скорости — своё окно «с»–«до» и свои лимиты внутри него.
    const scheduleToggle = checkboxRow(
      "Расписание скорости",
      "В заданное окно действуют отдельные лимиты приёма и отдачи.",
      settings.schedule_enabled ?? false,
    );
    const scheduleFromInput = h("input", {
      class: "input",
      attrs: { type: "time", value: minutesToTime(settings.schedule_from_min ?? 0), step: "60" },
    });
    const scheduleToInput = h("input", {
      class: "input",
      attrs: { type: "time", value: minutesToTime(settings.schedule_to_min ?? 0), step: "60" },
    });
    const scheduleDown = numberInput(settings.schedule_download_limit_kib ?? 0, {
      min: "0",
      max: String(MAX_LIMIT_KIB),
      step: "1",
    });
    const scheduleUp = numberInput(settings.schedule_upload_limit_kib ?? 0, {
      min: "0",
      max: String(MAX_LIMIT_KIB),
      step: "1",
    });
    const scheduleControls: HTMLInputElement[] = [
      scheduleFromInput,
      scheduleToInput,
      scheduleDown,
      scheduleUp,
    ];
    const scheduleGroup = h(
      "div",
      { class: "field" },
      scheduleToggle.row,
      h("div", { class: "field-row" }, field("С", scheduleFromInput), field("До", scheduleToInput)),
      h(
        "div",
        { class: "field-row" },
        field("Приём в окне, КиБ/с", scheduleDown),
        field("Отдача в окне, КиБ/с", scheduleUp),
      ),
      h("p", {
        class: "field__hint",
        text: "Вне окна действуют основные лимиты. «С» позже «До» — окно через полночь, одинаковое время выключает расписание. 0 — без ограничения.",
      }),
    );
    const applyScheduleState = (): void => {
      const on = scheduleToggle.input.checked;
      for (const control of scheduleControls) {
        control.disabled = !on;
      }
    };
    scheduleToggle.input.addEventListener("change", () => {
      applyScheduleState();
      showError(errorEl, null);
    });
    for (const control of scheduleControls) {
      control.addEventListener("input", () => showError(errorEl, null));
    }
    applyScheduleState();

    const seed = checkboxRow(
      "Раздавать после завершения",
      "Торрент продолжит отдавать данные после загрузки.",
      settings.seed_after_complete,
    );
    // 1.5: уведомление о завершении — рядом с раздачей, в секции поведения.
    const notify = checkboxRow(
      "Уведомлять о завершении загрузки",
      "Когда торрент скачан полностью, появляется уведомление.",
      settings.notify_on_complete ?? true,
    );
    // 1.7: последовательная загрузка по умолчанию для новых торрентов.
    const sequential = checkboxRow(
      "Последовательная загрузка по умолчанию",
      "Куски качаются по порядку: файл можно открывать, не дожидаясь конца загрузки.",
      settings.sequential ?? false,
    );
    // 1.9: автоматическая проверка обновлений. Доступна только в Windows-сборке:
    // в демо-режиме браузера проверять нечего.
    const autoUpdate = checkboxRow(
      "Проверять обновления автоматически",
      "При появлении новой версии в сайдбаре загорится значок «Обновление» — установку запускает пользователь.",
      settings.auto_update ?? true,
    );
    // 1.10: раскладка файлов и длина истории каталогов — как в qBittorrent
    // (Preferences: «Torrent content layout», «Save path history length»).
    let chosenLayout: ContentLayout = settings.content_layout ?? "original";
    const layoutSelect = createSelect({
      label: "Раскладка файлов новых торрентов",
      options: [
        { value: "original", label: "Как в раздаче" },
        { value: "subfolder", label: "Создавать папку" },
        { value: "no_subfolder", label: "Без папки" },
      ],
      value: chosenLayout,
      onChange: (value) => {
        chosenLayout = value as ContentLayout;
        showError(errorEl, null);
      },
    });
    selects.push(layoutSelect);
    const historyLength = numberInput(settings.save_path_history_length ?? 10, {
      min: "0",
      max: "99",
      step: "1",
    });
    // Шифрование соединений (1.9): как в qBittorrent — «предпочтительно» по
    // умолчанию, с откатом на открытое соединение.
    let chosenEncryption: EncryptionMode = settings.encryption ?? "preferred";
    const encryptionSelect = createSelect({
      label: "Шифрование соединений",
      options: [
        { value: "preferred", label: "Предпочтительно (с откатом)" },
        { value: "required", label: "Обязательно" },
        { value: "disabled", label: "Выключено" },
      ],
      value: chosenEncryption,
      onChange: (value) => {
        chosenEncryption = value as EncryptionMode;
        showError(errorEl, null);
      },
    });
    selects.push(encryptionSelect);
    const behaviorGroup = h(
      "div",
      { class: "field" },
      h("span", { class: "field__label", text: "Поведение" }),
      seed.row,
      notify.row,
      sequential.row,
      autoUpdate.row,
      h(
        "div",
        { class: "field-row" },
        field("Раскладка файлов новых торрентов", layoutSelect.element),
        field("Сколько каталогов помнить", historyLength),
      ),
      h("div", { class: "field-row" }, field("Шифрование соединений", encryptionSelect.element)),
      h("p", {
        class: "field__hint",
        text: "Шифрование (MSE/PE) маскирует трафик BitTorrent от простого распознавания и помогает соединяться с пирами, которым оно нужно. «Предпочтительно» пробует шифрование и откатывается на открытое соединение, если пир его не поддерживает.",
      }),
      h("p", {
        class: "field__hint",
        text: "Раскладка определяет, появится ли папка с именем раздачи. История каталогов — подсказки в поле «Папка загрузки»: 0 выключает их, максимум 99.",
      }),
    );

    // 1.7 (баг-репорт): ассоциация .torrent — переключатель, живая строка состояния
    // и «Починить ассоциацию». Состояние читается асинхронно при открытии окна.
    const associate = checkboxRow(
      "Связывать файлы .torrent с Torrenta",
      "Двойной клик по .torrent открывает Torrenta и добавляет загрузку; сломанная привязка чинится при старте.",
      settings.associate_files ?? true,
    );
    const assocStatus = h("p", { class: "assoc__status", attrs: { role: "status" } });
    const assocRepair = button("Починить ассоциацию", "btn--ghost assoc__repair");
    const assocHint = h("p", { class: "assoc__hint" });
    const assocGroup = h(
      "div",
      { class: "field" },
      h("span", { class: "field__label", text: "Ассоциация файлов" }),
      associate.row,
      assocStatus,
      h("div", { class: "assoc__row" }, assocRepair, assocHint),
    );

    /** Строка состояния: тон как у заметок в карточке торрента (1.7). */
    const setAssocStatus = (text: string, tone: "ok" | "warn" | "error" | "muted"): void => {
      setText(assocStatus, text);
      toggleClass(assocStatus, "is-ok", tone === "ok");
      toggleClass(assocStatus, "is-warn", tone === "warn");
      toggleClass(assocStatus, "is-error", tone === "error");
      toggleClass(assocStatus, "is-muted", tone === "muted");
    };

    /** Итог вызова бэкенда: наша привязка, чужая (с пояснением) или платформа без ассоциаций. */
    const describeAssoc = (state: AssociationDto): { text: string; tone: "ok" | "warn" | "muted" } => {
      if (state.isOwner) {
        return { text: "Torrenta открывает файлы .torrent", tone: "ok" };
      }
      if (!state.available) {
        // Вне Windows бэкенд сам объясняет причину в message — показываем её.
        return {
          text: state.message?.trim() || "Ассоциация файлов поддерживается только в Windows",
          tone: "muted",
        };
      }
      const fallback = state.handler
        ? `Файлы .torrent открывает другая программа: ${state.handler}`
        : "Файлы .torrent не открываются: привязки нет";
      return { text: state.message?.trim() || fallback, tone: "warn" };
    };

    let assocBusy = false;
    const applyAssocButtons = (): void => {
      const off = !associate.input.checked;
      assocRepair.disabled = off || assocBusy;
      setAttr(
        assocRepair,
        "title",
        off ? "Включите переключатель «Связывать файлы .torrent с Torrenta»" : null,
      );
      setText(
        assocHint,
        off
          ? "Включите переключатель — без него привязка не восстанавливается."
          : "Привязка к текущей сборке: если .torrent открывает другая программа, нажмите кнопку.",
      );
    };

    const loadAssocStatus = async (): Promise<void> => {
      try {
        const engine = await requireEngineApi();
        const state = await engine.associationStatus();
        if (!modal.dialog.isConnected) {
          return;
        }
        const view = describeAssoc(state);
        setAssocStatus(view.text, view.tone);
      } catch (reason: unknown) {
        if (modal.dialog.isConnected) {
          setAssocStatus(messageOf(reason), "error");
        }
      }
    };

    associate.input.addEventListener("change", () => {
      applyAssocButtons();
      showError(errorEl, null);
    });
    applyAssocButtons();
    void loadAssocStatus();

    assocRepair.addEventListener("click", () => {
      if (assocRepair.disabled) {
        return;
      }
      assocBusy = true;
      setText(assocRepair, "Проверяем…");
      applyAssocButtons();
      void (async () => {
        try {
          const engine = await requireEngineApi();
          const state = await engine.repairAssociation();
          if (!modal.dialog.isConnected) {
            return;
          }
          if (state.isOwner) {
            // Вызов вернул новое состояние: отдельный опрос статуса не нужен.
            setAssocStatus(
              state.repaired ? "Ассоциация восстановлена" : "Torrenta уже открывает файлы .torrent",
              "ok",
            );
          } else {
            const view = describeAssoc(state);
            setAssocStatus(view.text, view.tone);
          }
        } catch (reason: unknown) {
          if (modal.dialog.isConnected) {
            setAssocStatus(messageOf(reason), "error");
          }
        } finally {
          assocBusy = false;
          if (modal.dialog.isConnected) {
            setText(assocRepair, "Починить ассоциацию");
            applyAssocButtons();
          }
        }
      })();
    });

    // 1.3: очередь — сколько торрентов качать и раздавать одновременно.
    const maxActiveDowns = numberInput(settings.max_active_downloads, { min: "0", max: "100", step: "1" });
    const maxActiveSeeds = numberInput(settings.max_active_seeds, { min: "0", max: "100", step: "1" });
    const queueGroup = h(
      "div",
      { class: "field" },
      h("span", { class: "field__label", text: "Очередь и активность" }),
      h(
        "div",
        { class: "field-row" },
        field("Одновременно скачивать", maxActiveDowns),
        field("Одновременно раздавать", maxActiveSeeds),
      ),
      h("p", {
        class: "field__hint",
        text: "0 — без ограничения: одновременно работают все торренты. Для экономии соединений роутера оставьте 5.",
      }),
    );

    // 1.6: сеть — DHT, PEX, проброс порта на роутере, web seeds, порт DHT и прокси.
    const dht = checkboxRow(
      "DHT",
      "Искать пиров без трекера через распределённую хеш-таблицу (BEP 5).",
      settings.dht ?? true,
    );
    const pex = checkboxRow(
      "PEX",
      "Обмениваться адресами пиров с подключёнными клиентами (BEP 11).",
      settings.pex ?? true,
    );
    const portMapping = checkboxRow(
      "UPnP / NAT-PMP",
      "Просить роутер открыть порт прослушивания автоматически.",
      settings.port_mapping ?? true,
    );
    const webSeeds = checkboxRow(
      "Web seeds",
      "Качать данные по HTTP из url-list в .torrent (BEP 19).",
      settings.web_seeds ?? true,
    );
    const dhtPort = numberInput(settings.dht_port ?? 0, { min: "0", max: "65535", step: "1" });
    const globalMaxConnections = numberInput(settings.global_max_connections ?? 400, {
      min: "1",
      max: "2000",
      step: "1",
    });
    const connectionSpeed = numberInput(settings.connection_speed ?? 10, {
      min: "1",
      max: "100",
      step: "1",
    });
    const proxyInput = h("input", {
      class: "input",
      attrs: {
        type: "text",
        value: settings.proxy ?? "",
        placeholder: "Без прокси",
        spellcheck: "false",
        autocomplete: "off",
      },
    });
    proxyInput.addEventListener("input", () => showError(errorEl, null));
    // uTP (BEP 29): второй транспорт поверх UDP — соединения с пирами, у
    // которых открыт только UDP-порт, и «вежливая» отдача в общий канал.
    const utp = checkboxRow(
      "Использовать uTP (UDP-транспорт)",
      "Соединения по UDP в дополнение к TCP: помогает с пирами, которым TCP недоступен. Требует, чтобы входящий UDP-порт не был занят другой программой.",
      settings.utp ?? true,
    );    const networkGroup = h(
      "div",
      { class: "field" },
      h("span", { class: "field__label", text: "Сеть" }),
      dht.row,
      pex.row,
      utp.row,
      portMapping.row,
      webSeeds.row,
      h("div", { class: "field-row" }, field("Порт DHT", dhtPort), field("Прокси", proxyInput)),
      h(
        "div",
        { class: "field-row" },
        field("Максимум соединений всего", globalMaxConnections),
        field("Новых подключений в секунду", connectionSpeed),
      ),
      h("p", {
        class: "field__hint",
        text: "Порт DHT 0 — свободный UDP-порт автоматически. Прокси: пусто — выключен; socks5://host:port или http://host:port, с логином и паролем — socks5://user:pass@host:port. Общий лимит соединений и темп подключений действуют на все торренты вместе — так роутер не переполняет таблицу NAT.",
      }),
    );

    // 1.6: лимиты раздачи — по ratio и по времени.
    const seedRatio = numberInput(settings.seed_ratio_limit ?? 0, { min: "0", step: "0.1" });
    const seedTime = numberInput(settings.seed_time_limit_min ?? 0, {
      min: "0",
      max: "4294967295",
      step: "1",
    });
    const seedGoalGroup = h(
      "div",
      { class: "field" },
      h("span", { class: "field__label", text: "Раздача" }),
      h(
        "div",
        { class: "field-row" },
        field("Ограничение по ratio", seedRatio),
        field("Ограничение по времени раздачи, мин", seedTime),
      ),
      h("p", {
        class: "field__hint",
        text: "0 — без ограничения. Раздача останавливается, когда достигнут любой из лимитов.",
      }),
    );

    // 1.2: автозагрузка и поведение окна в трее.
    const autostart = checkboxRow(
      "Запускать при входе в Windows",
      "Torrenta будет добавляться в автозагрузку текущего пользователя.",
      settings.autostart,
    );
    const startMinimized = checkboxRow(
      "Запускать свёрнутым в трей",
      "При запуске окно не открывается — приложение работает в трее.",
      settings.start_minimized,
    );
    const closeToTray = checkboxRow(
      "При закрытии окна сворачивать в трей",
      "Крестик скрывает окно, загрузки продолжаются. Выход — через значок Torrenta в трее.",
      settings.close_to_tray,
    );
    // 1.5: восстановление списка при запуске — в секции запуска.
    const restoreSession = checkboxRow(
      "Восстанавливать список торрентов при запуске",
      "После перезапуска в списке снова появятся торренты из прошлой сессии.",
      settings.restore_session ?? true,
    );
    const trayGroup = h(
      "div",
      { class: "field" },
      h("span", { class: "field__label", text: "Запуск и трей" }),
      autostart.row,
      startMinimized.row,
      closeToTray.row,
      restoreSession.row,
    );

    let theme: "dark" | "light" = settings.theme === "light" ? "light" : "dark";
    const themeSelect = createSelect({
      label: "Тема оформления",
      options: [
        { value: "dark", label: "Тёмная" },
        { value: "light", label: "Светлая" },
      ],
      value: theme,
      onChange: (value) => {
        theme = value === "light" ? "light" : "dark";
        showError(errorEl, null);
      },
    });
    selects.push(themeSelect);
    const themeField = fieldBlock("Тема оформления", themeSelect.element);

    // «Запоминать последний путь» — только здесь (в диалоге добавления галочку
    // убрали): настройка решает, с какого каталога открывается диалог.
    const rememberPath = checkboxRow(
      "Запоминать последний путь загрузки",
      "Окно добавления торрента открывается с последним использованным каталогом, а не с каталогом по умолчанию.",
      settings.remember_last_save_path ?? false,
    );

    // «Запускать свёрнутым в трей» имеет смысл только при автозапуске: при
    // обычном запуске программа открывается видимой (запрос 1.9).
    const applyTrayDependency = (): void => {
      const enabled = autostart.input.checked;
      startMinimized.input.disabled = !enabled;
      startMinimized.row.classList.toggle("is-disabled", !enabled);
      if (!enabled) {
        startMinimized.input.checked = false;
      }
    };
    autostart.input.addEventListener("change", applyTrayDependency);
    applyTrayDependency();

    const errorEl = formError();
    modal.body.append(
      // Порядок блоков — по запросу 1.9: запуск и трей, раздача, поведение,
      // каталог загрузки, сеть, затем всё остальное.
      trayGroup,
      seedGoalGroup,
      behaviorGroup,
      dirField,
      rememberPath.row,
      watchField,
      networkGroup,
      h(
        "div",
        { class: "field-row" },
        fieldBlock("Ограничение приёма", downSelect.element),
        fieldBlock("Ограничение отдачи", upSelect.element),
      ),
      h(
        "div",
        { class: "field-row" },
        field("Порт прослушивания", port),
        field("Пиров на торрент", maxPeers),
      ),
      scheduleGroup,
      assocGroup,
      queueGroup,
      themeField,
      errorEl,
      h("p", { class: "modal__hint", text: "Порт 0 — выбрать свободный автоматически. Лимит 0 — без ограничения." }),
    );

    const cancel = button("Отмена", "btn--ghost");
    const save = button("Сохранить", "btn--primary");
    modal.footer.append(cancel, save);

    const readNumber = (input: HTMLInputElement): number => {
      const raw = input.value.trim();
      return raw === "" ? Number.NaN : Number(raw);
    };

    // 1.7: значения расписания. Даже при выключенном окне отправляем то, что видно,
    // чтобы движок сохранил цифры — пригодятся, когда окно включат снова.
    const scheduleFromValue = (): number => {
      const parsed = timeToMinutes(scheduleFromInput.value);
      return Number.isFinite(parsed) ? parsed : (settings.schedule_from_min ?? 0);
    };
    const scheduleToValue = (): number => {
      const parsed = timeToMinutes(scheduleToInput.value);
      return Number.isFinite(parsed) ? parsed : (settings.schedule_to_min ?? 0);
    };

    function validate(): string | null {
      if (dirInput.value.trim() === "") {
        return "Укажите каталог загрузки";
      }
      const portValue = readNumber(port);
      const peers = readNumber(maxPeers);
      if (!Number.isFinite(portValue) || !Number.isInteger(portValue) || portValue < 0 || portValue > 65535) {
        return "Порт — целое число от 0 до 65535";
      }
      if (!Number.isFinite(peers) || !Number.isInteger(peers) || peers < 1 || peers > 500) {
        return "Пиров на торрент — целое число от 1 до 500";
      }
      const globalConnections = readNumber(globalMaxConnections);
      if (
        !Number.isFinite(globalConnections) ||
        !Number.isInteger(globalConnections) ||
        globalConnections < 1 ||
        globalConnections > 2000
      ) {
        return "Максимум соединений — целое число от 1 до 2000";
      }
      const speed = readNumber(connectionSpeed);
      if (!Number.isFinite(speed) || !Number.isInteger(speed) || speed < 1 || speed > 100) {
        return "Новых подключений в секунду — целое число от 1 до 100";
      }
      const activeDowns = readNumber(maxActiveDowns);
      const activeSeeds = readNumber(maxActiveSeeds);
      if (!Number.isFinite(activeDowns) || !Number.isInteger(activeDowns) || activeDowns < 0 || activeDowns > 100) {
        return "Одновременно скачивать — целое число от 0 до 100";
      }
      if (!Number.isFinite(activeSeeds) || !Number.isInteger(activeSeeds) || activeSeeds < 0 || activeSeeds > 100) {
        return "Одновременно раздавать — целое число от 0 до 100";
      }
      // 1.6: порт DHT, прокси и лимиты раздачи.
      const dhtPortValue = readNumber(dhtPort);
      if (
        !Number.isFinite(dhtPortValue) ||
        !Number.isInteger(dhtPortValue) ||
        dhtPortValue < 0 ||
        dhtPortValue > 65535
      ) {
        return "Порт DHT — целое число от 0 до 65535";
      }
      const proxyIssue = proxyProblem(proxyInput.value);
      if (proxyIssue) {
        return proxyIssue;
      }
      const ratioValue = readNumber(seedRatio);
      if (!Number.isFinite(ratioValue) || ratioValue < 0) {
        return "Ограничение по ratio — число не меньше 0";
      }
      const minutesValue = readNumber(seedTime);
      if (
        !Number.isFinite(minutesValue) ||
        !Number.isInteger(minutesValue) ||
        minutesValue < 0 ||
        minutesValue > 4_294_967_295
      ) {
        return "Ограничение по времени раздачи — целое число минут, не меньше 0";
      }
      // 1.7: окно расписания скорости.
      if (scheduleToggle.input.checked) {
        const fromValue = timeToMinutes(scheduleFromInput.value);
        const toValue = timeToMinutes(scheduleToInput.value);
        if (!Number.isFinite(fromValue) || !Number.isFinite(toValue)) {
          return "Расписание: укажите время «с» и «до» в формате ЧЧ:ММ";
        }
        if (fromValue === toValue) {
          return "Расписание: время «с» и «до» не должно совпадать — иначе окно пустое";
        }
        const windowDown = readNumber(scheduleDown);
        const windowUp = readNumber(scheduleUp);
        if (!Number.isFinite(windowDown) || !Number.isInteger(windowDown) || windowDown < 0 || windowDown > MAX_LIMIT_KIB) {
          return `Расписание: приём — целое число от 0 до ${MAX_LIMIT_KIB} КиБ/с`;
        }
        if (!Number.isFinite(windowUp) || !Number.isInteger(windowUp) || windowUp < 0 || windowUp > MAX_LIMIT_KIB) {
          return `Расписание: отдача — целое число от 0 до ${MAX_LIMIT_KIB} КиБ/с`;
        }
      }
      return null;
    }

    browse.addEventListener("click", () => {
      dirInput.disabled = true;
      void handlers
        .onBrowseDir()
        .then((picked) => {
          if (picked) {
            dirInput.value = picked;
          }
        })
        .catch((reason: unknown) => showError(errorEl, messageOf(reason)))
        .finally(() => {
          dirInput.disabled = false;
        });
    });

    // 1.5: папка наблюдения задаётся диалогом; «Очистить» выключает наблюдение.
    watchPick.addEventListener("click", () => {
      watchPick.disabled = true;
      void handlers
        .onPickWatchDir()
        .then((picked) => {
          if (picked) {
            watchDir = picked;
            watchInput.value = picked;
            showError(errorEl, null);
          }
        })
        .catch((reason: unknown) => showError(errorEl, messageOf(reason)))
        .finally(() => {
          watchPick.disabled = false;
        });
    });
    watchClear.addEventListener("click", () => {
      watchDir = "";
      watchInput.value = "";
      showError(errorEl, null);
    });

    cancel.addEventListener("click", () => {
      if (!(modal.dialog.classList.contains("is-busy"))) {
        modal.close();
      }
    });
    save.addEventListener("click", () => {
      const problem = validate();
      if (problem) {
        showError(errorEl, problem);
        // Ошибка стоит в конце прокручиваемого тела — показываем её сразу (1.6).
        errorEl.scrollIntoView({ block: "nearest" });
        return;
      }
      const next: SettingsDto = {
        ...settings,
        download_dir: dirInput.value.trim(),
        max_peers: Math.round(readNumber(maxPeers)),
        global_max_connections: Math.round(readNumber(globalMaxConnections)),
        connection_speed: Math.round(readNumber(connectionSpeed)),
        download_limit_kib: downLimit,
        upload_limit_kib: upLimit,
        listen_port: Math.round(readNumber(port)),
        seed_after_complete: seed.input.checked,
        max_active_downloads: Math.round(readNumber(maxActiveDowns)),
        max_active_seeds: Math.round(readNumber(maxActiveSeeds)),
        autostart: autostart.input.checked,
        start_minimized: startMinimized.input.checked,
        close_to_tray: closeToTray.input.checked,
        watch_dir: watchDir.trim(),
        notify_on_complete: notify.input.checked,
        restore_session: restoreSession.input.checked,
        // 1.6: сеть и лимиты раздачи.
        dht: dht.input.checked,
        pex: pex.input.checked,
        dht_port: Math.round(readNumber(dhtPort)),
        proxy: proxyInput.value.trim(),
        port_mapping: portMapping.input.checked,
        web_seeds: webSeeds.input.checked,
        seed_ratio_limit: Math.round(readNumber(seedRatio) * 100) / 100,
        seed_time_limit_min: Math.round(readNumber(seedTime)),
        // 1.7: последовательная загрузка по умолчанию и окно расписания.
        associate_files: associate.input.checked,
        // 1.9: раскладка файлов, режим шифрования и история каталогов — без них
        // сохранение затирало бы эти поля значениями по умолчанию.
        content_layout: chosenLayout,
        encryption: chosenEncryption,
        utp: utp.input.checked,
        save_path_history_length: Math.max(
          0,
          Math.min(99, Math.round(readNumber(historyLength) || 0)),
        ),
        save_path_history: settings.save_path_history ?? [],
        remember_last_save_path: rememberPath.input.checked,
        sequential: sequential.input.checked,
        schedule_enabled: scheduleToggle.input.checked,
        schedule_from_min: scheduleFromValue(),
        schedule_to_min: scheduleToValue(),
        schedule_download_limit_kib: Math.max(0, Math.round(readNumber(scheduleDown) || 0)),
        schedule_upload_limit_kib: Math.max(0, Math.round(readNumber(scheduleUp) || 0)),
        theme,
        auto_shutdown: settings.auto_shutdown,
      };
      run(modal, save, errorEl, () => handlers.onSave(next));
    });

    const destroySelects = (): void => {
      for (const select of selects) {
        select.destroy();
      }
    };
    modal.onClose(destroySelects);

    // Настройки длинные: фокус на первом текстовом поле прокручивал окно к
    // «Каталогу загрузки» (4-й блок), и открывались они не с «Запуска и трей».
    // Оставляем фокус на диалоге и фиксируем прокрутку сверху.
    modal.body.scrollTop = 0;
  }

  /**
   * Редактор трекеров торрента (1.7): строки адресов, «Добавить», удаление и
   * «Сохранить». Пустой список разрешён — торрент просто будет искать пиров
   * через DHT и PEX. После записи движок сразу анонсируется на новых трекерах.
   */
  function openTrackerEditor(id: number): void {
    closeAll();
    const modal = openRoot({ title: "Редактор трекеров", className: "modal--trackers" });

    const rowsHost = h("div", { class: "tracker-list" });
    const emptyHint = h("p", {
      class: "field__hint",
      text: "Пустой список разрешён: торрент будет искать пиров через DHT и PEX.",
    });
    const addButton = h(
      "button",
      { class: "btn btn--ghost tracker-add", attrs: { type: "button" } },
      icon("plus", 15),
      h("span", { text: "Добавить" }),
    );
    const errorEl = formError();
    const tip = h("p", {
      class: "modal__hint",
      text: "Адрес начинается с http://, https:// или udp://. Повторы и пустые строки отбрасываются, не больше 100 трекеров.",
    });
    modal.body.append(rowsHost, emptyHint, addButton, errorEl, tip);

    const inputs: HTMLInputElement[] = [];

    const syncEmpty = (): void => {
      emptyHint.hidden = inputs.length !== 0;
      addButton.disabled = inputs.length >= MAX_TRACKERS;
    };

    const addRow = (value: string, focus: boolean): void => {
      const input = h("input", {
        class: "input tracker-row__input",
        attrs: {
          type: "text",
          value,
          placeholder: "udp://tracker.example.org:1337/announce",
          spellcheck: "false",
          autocomplete: "off",
        },
      });
      input.addEventListener("input", () => {
        input.classList.remove("is-invalid");
        showError(errorEl, null);
      });
      const remove = h("button", {
        class: "icon-btn icon-btn--sm icon-btn--danger tracker-row__remove",
        attrs: { type: "button", "aria-label": "Удалить трекер", title: "Удалить трекер" },
      });
      remove.append(icon("trash", 15));
      const row = h("div", { class: "tracker-row" }, input, remove);
      remove.addEventListener("click", () => {
        const index = inputs.indexOf(input);
        if (index >= 0) {
          inputs.splice(index, 1);
        }
        row.remove();
        showError(errorEl, null);
        syncEmpty();
        addButton.focus();
      });
      inputs.push(input);
      rowsHost.append(row);
      syncEmpty();
      if (focus) {
        input.focus();
      }
    };

    /**
     * Список из строк: пустые и повторы (без учёта регистра) отбрасываем,
     * неверную схему подсвечиваем и дальше не пускаем.
     */
    const readRows = (): { urls: string[]; problem: string | null } => {
      const urls: string[] = [];
      const seen = new Set<string>();
      let problem: string | null = null;
      for (const input of inputs) {
        input.classList.remove("is-invalid");
        const value = input.value.trim();
        if (value === "") {
          continue;
        }
        const lower = value.toLowerCase();
        if (!TRACKER_PREFIXES.some((prefix) => lower.startsWith(prefix))) {
          input.classList.add("is-invalid");
          problem ??= `Неверный адрес трекера: ${value} — нужен http://, https:// или udp://`;
          continue;
        }
        if (seen.has(lower)) {
          continue;
        }
        seen.add(lower);
        urls.push(value);
      }
      if (problem === null && urls.length > MAX_TRACKERS) {
        problem = `Слишком много трекеров: не больше ${MAX_TRACKERS}`;
      }
      return { urls, problem };
    };

    const cancel = button("Отмена", "btn--ghost");
    const save = button("Сохранить", "btn--primary");
    modal.footer.append(cancel, save);

    cancel.addEventListener("click", () => {
      if (!modal.dialog.classList.contains("is-busy")) {
        modal.close();
      }
    });
    addButton.addEventListener("click", () => {
      if (inputs.length >= MAX_TRACKERS) {
        showError(errorEl, `Слишком много трекеров: не больше ${MAX_TRACKERS}`);
        return;
      }
      addRow("", true);
      showError(errorEl, null);
    });
    save.addEventListener("click", () => {
      const { urls, problem } = readRows();
      if (problem !== null) {
        showError(errorEl, problem);
        return;
      }
      // Пустой список — тоже валидное состояние: чистим трекеры и полагаемся на DHT.
      run(modal, save, errorEl, async () => {
        const api = await requireEngineApi();
        await api.setTorrentTrackers(id, urls);
      });
    });

    addButton.disabled = true;
    modal.setBusy(true);
    void requireEngineApi()
      .then((api) => api.torrentTrackers(id))
      .then((urls) => {
        for (const url of urls) {
          addRow(url, false);
        }
      })
      .catch((reason: unknown) => showError(errorEl, messageOf(reason)))
      .finally(() => {
        modal.setBusy(false);
        syncEmpty();
        if (modal.dialog.isConnected) {
          focusFirst(modal, ".tracker-row__input");
        }
      });
  }

  /** Окно «Обновление Torrenta» (1.9): что нового и установка с прогрессом. */
  function openUpdate(state: UpdateStateDto, handlers: UpdateHandlers): void {
    closeAll();
    const modal = openRoot({ title: "Обновление Torrenta", className: "modal--update" });
    const errorEl = formError();
    const version = state.available ?? "";
    const sizeText = state.asset_size > 0 ? ` · ${fmtBytes(state.asset_size)}` : "";

    const notes = h("p", { class: "update__notes" });
    const notesText = (state.notes ?? "").trim();
    notes.textContent =
      notesText === ""
        ? "Описание изменений доступно на странице релиза."
        : notesText.length > 600
          ? `${notesText.slice(0, 600).trim()}…`
          : notesText;

    const progressFill = h("i", { class: "update__bar-fill" });
    const progressBar = h(
      "div",
      {
        class: "update__bar",
        attrs: { role: "progressbar", "aria-valuemin": "0", "aria-valuemax": "100" },
      },
      progressFill,
    );
    const progressText = h("p", { class: "update__progress-text num", attrs: { role: "status" } });
    const progress = h(
      "div",
      { class: "update__progress" },
      progressBar,
      progressText,
    );
    progress.hidden = true;

    const install = button("Скачать и установить", "btn--primary");
    const page = state.page_url ? button("Что нового", "btn--ghost") : null;
    const later = button("Позже", "btn--ghost");

    let unsubscribe: (() => void) | null = null;
    modal.onClose(() => unsubscribe?.());

    install.addEventListener("click", () => {
      install.disabled = true;
      if (page) {
        page.disabled = true;
      }
      later.disabled = true;
      progress.hidden = false;
      progressFill.style.width = "0%";
      setAttr(progressBar, "aria-valuenow", "0");
      setText(progressText, "Готовим скачивание…");
      showError(errorEl, null);
      void handlers.onInstall().catch((reason: unknown) => {
        showError(errorEl, messageOf(reason));
        install.disabled = false;
        if (page) {
          page.disabled = false;
        }
        later.disabled = false;
      });
    });

    void handlers
      .subscribeProgress((event) => {
        const percent =
          event.percent ?? (event.total > 0 ? (event.received / event.total) * 100 : null);
        if (percent === null) {
          setText(progressText, `Скачано ${fmtBytes(event.received)}`);
          return;
        }
        const value = Math.max(0, Math.min(100, percent));
        progressFill.style.width = `${value.toFixed(1)}%`;
        setAttr(progressBar, "aria-valuenow", String(Math.round(value)));
        setText(
          progressText,
          event.total > 0
            ? `Скачано ${fmtBytes(event.received)} из ${fmtBytes(event.total)} · ${Math.round(value)}%`
            : `Скачано ${fmtBytes(event.received)}`,
        );
      })
      .then((off) => {
        unsubscribe = off;
      })
      .catch(() => {
        // Прогресс — удобство, а не условие установки: без него окно работает.
      });

    later.addEventListener("click", () => modal.close());
    page?.addEventListener("click", () => {
      if (state.page_url) {
        handlers.onOpenPage(state.page_url);
      }
    });

    modal.body.replaceChildren(
      h(
        "div",
        { class: "update" },
        h(
          "p",
          { class: "update__versions num" },
          h("span", { text: `Сейчас ${state.current_version}` }),
          h("span", { class: "update__arrow", text: "→" }),
          h("span", { class: "update__next", text: version }),
          sizeText === "" ? null : h("span", { class: "update__size", text: sizeText }),
        ),
        h("h3", { class: "update__title", text: "Что нового" }),
        notes,
        progress,
      ),
      errorEl,
    );

    const footer: HTMLElement[] = [later];
    if (page) {
      footer.push(page);
    }
    footer.push(install);
    modal.footer.replaceChildren(...footer);
    install.focus();
  }
  function confirmRemove(name: string, onConfirm: (deleteFiles: boolean) => Promise<void>): void {
    closeAll();
    const modal = openRoot({ title: "Удалить торрент?", className: "modal--confirm" });
    const text = h("p", { class: "modal__text" });
    text.append(
      document.createTextNode("Торрент «"),
      h("span", { class: "modal__text-name", text: name }),
      document.createTextNode("» будет удалён из списка."),
    );
    const files = checkboxRow(
      "Удалить скачанные файлы",
      "Данные будут удалены с диска без возможности восстановления.",
      false,
    );
    const errorEl = formError();
    modal.body.append(text, files.row, errorEl);

    const cancel = button("Отмена", "btn--ghost");
    const remove = button("Удалить", "btn--danger");
    modal.footer.append(cancel, remove);

    cancel.addEventListener("click", () => {
      if (!(modal.dialog.classList.contains("is-busy"))) {
        modal.close();
      }
    });
    remove.addEventListener("click", () => {
      run(modal, remove, errorEl, () => onConfirm(files.input.checked));
    });

    focusFirst(modal, ".modal__foot button");
  }

  function closeAll(): void {
    while (stack.length > 0) {
      const top = stack[stack.length - 1];
      if (top) {
        top.handle.close();
      }
    }
  }

  return {
    isOpen() {
      return stack.length > 0;
    },
    closeAll,
    openAdd,
    openSettings,
    openTrackerEditor,
    openUpdate,
    confirmRemove,
  };
}
