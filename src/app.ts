import type { EngineApi } from "./api/engine";
import { createEngineApi, isTauriRuntime } from "./api/engine";
import type {
  AppPayload,
  AutoShutdownState,
  FilePriority,
  FilterKey,
  SettingsDto,
  TorrentSnapshot,
  TorrentSource,
  TorrentState,
  UpdateStateDto,
} from "./api/types";
import { NO_LIMIT, SPEED_STEPS } from "./api/types";
import { messageOf } from "./lib/dom";
import { closeMenu, openMenu, type MenuItem } from "./ui/menu";
import { createDetails, type DetailsPanel } from "./ui/details";
import { createList, type ContextAnchor, type TorrentList } from "./ui/list";
import { createModalHost } from "./ui/modals";
import { createSidebar } from "./ui/sidebar";
import { createStatusbar } from "./ui/statusbar";
import { createToaster } from "./ui/toasts";
import { AppStore, type AppState, type Theme } from "./state/store";
import { activeCount, findTorrent, isActiveState } from "./state/view";

const THEME_KEY = "torrenta:theme";
const DARK_THEME_COLOR = "#0f1319";
const LIGHT_THEME_COLOR = "#f2f5f9";

function must<T extends Element>(selector: string): T {
  const node = document.querySelector<T>(selector);
  if (!node) {
    throw new Error(`Не найден элемент ${selector}`);
  }
  return node;
}

function readStoredTheme(): Theme | null {
  try {
    const value = window.localStorage.getItem(THEME_KEY);
    return value === "dark" || value === "light" ? value : null;
  } catch {
    return null;
  }
}

function persistTheme(theme: Theme): void {
  try {
    window.localStorage.setItem(THEME_KEY, theme);
  } catch {
    // Приватный режим без localStorage — тема просто не запомнится.
  }
}

function applyTheme(theme: Theme): void {
  const root = document.documentElement;
  root.dataset.theme = theme;
  root.style.colorScheme = theme;
  document
    .querySelector('meta[name="theme-color"]')
    ?.setAttribute("content", theme === "dark" ? DARK_THEME_COLOR : LIGHT_THEME_COLOR);
}

function isMagnetLink(value: string): boolean {
  return /^magnet:\?/i.test(value.trim());
}

/** Внешний источник приходит строкой: либо magnet-ссылка, либо путь к .torrent (1.4). */
function sourceFromText(text: string): TorrentSource {
  return isMagnetLink(text)
    ? { kind: "magnet", link: text.trim() }
    : { kind: "path", path: text };
}

/** Ступени ограничения скорости — общие для меню торрента (0 = без ограничения). */
function limitItems(current: number, apply: (value: number) => void): MenuItem[] {
  const items: MenuItem[] = SPEED_STEPS.map((step) => ({
    label: step === NO_LIMIT ? "Без ограничения" : `${step} КиБ/с`,
    checked: current === step,
    onSelect: () => apply(step),
  }));
  if (!SPEED_STEPS.includes(current)) {
    items.push({ label: `${current} КиБ/с`, checked: true, onSelect: () => apply(current) });
  }
  return items;
}

export function mountApp(): void {
  const appEl = must<HTMLElement>("#app");
  const sidebarMount = must<HTMLElement>("#sidebar");
  const listMount = must<HTMLElement>("#list");
  const detailsMount = must<HTMLElement>("#details");
  const statusbarMount = must<HTMLElement>("#statusbar");
  const toastMount = must<HTMLElement>("#toasts");
  const modalRoot = must<HTMLElement>("#modal-root");
  const dropOverlay = must<HTMLElement>("#drop-overlay");

  const initialTheme = readStoredTheme() ?? "dark";
  applyTheme(initialTheme);

  const store = new AppStore({
    mode: isTauriRuntime() ? "tauri" : "mock",
    payload: null,
    ready: false,
    fatalError: null,
    filter: "all",
    query: "",
    sort: "added",
    selectedId: null,
    detailsOpen: false,
    theme: initialTheme,
  });

  const toaster = createToaster(toastMount);
  const modals = createModalHost(modalRoot);

  let engine: EngineApi | null = null;
  let unsubscribe: (() => void) | null = null;
  let unsubscribeAuto: (() => void) | null = null;
  let unsubscribeOpen: (() => void) | null = null;
  let unsubscribeUpdate: (() => void) | null = null;
  let unsubscribeUpdateProgress: (() => void) | null = null;
  /** Последнее состояние проверки обновлений: из него берётся номер версии. */
  let updateState: UpdateStateDto | null = null;
  let stopDrop: (() => void) | null = null;
  let tornDown = false;
  let autoState: AutoShutdownState = { enabled: false, pending_seconds: null };

  const api = (): EngineApi => {
    if (!engine) {
      throw new Error("Движок ещё подключается");
    }
    return engine;
  };

  const fail = (reason: unknown, title = "Не удалось выполнить"): void => {
    toaster.push("error", title, messageOf(reason));
  };

  const state = (): AppState => store.state;

  function setDetailsOpen(open: boolean): void {
    appEl.dataset.details = open ? "open" : "closed";
  }

  // --- Добавление торрентов (контракт 4.1) --------------------------------

  async function openAdd(source: TorrentSource | null = null): Promise<void> {
    // Настройки дают три вещи: каталог по умолчанию (или последний
    // использованный), историю поля и раскладку файлов — как в qBittorrent.
    let settings: SettingsDto | null = null;
    try {
      settings = await api().getSettings();
    } catch {
      // Настройки недоступны — движок возьмёт значения по умолчанию.
    }
    const history = settings?.save_path_history ?? [];
    const savePath =
      settings === null
        ? ""
        : settings.remember_last_save_path && history.length > 0
          ? history[0] ?? ""
          : settings.download_dir;
    modals.openAdd(
      {
        source,
        savePath,
        history,
        historyLength: settings?.save_path_history_length ?? 10,
        contentLayout: settings?.content_layout ?? "original",
        rememberLastSavePath: settings?.remember_last_save_path ?? false,
      },
      {
        onPreview: (src) => api().preview(src),
        onAdd: async (src, options) => {
          const result = await api().addTorrent(src, options);
          store.patch({ selectedId: result.id });
          toaster.push("success", "Торрент добавлен", result.name);
        },
        onPickSource: async () => {
          try {
            const sources = await api().pickTorrentFiles();
            const [first, ...rest] = sources;
            // Мультивыбор: раньше возвращался только первый файл, остальные
            // молча терялись. Лишние добавляем сразу (как при drag&drop), а
            // первый отдаём в диалог — там видно каталог и раскладку.
            if (rest.length > 0) {
              await addDirectly(rest);
            }
            return first ?? null;
          } catch (reason) {
            fail(reason, "Не удалось открыть файл");
            return null;
          }
        },
        onBrowseDir: () => api().pickDownloadDir(),
      },
    );
  }

  /** Несколько источников сразу (мультивыбор в диалоге / drag&drop): первый — в диалог. */
  async function addSources(sources: TorrentSource[]): Promise<void> {
    if (sources.length === 0) {
      return;
    }
    if (sources.length === 1) {
      const only = sources[0];
      if (only) {
        await openAdd(only);
      }
      return;
    }
    await addDirectly(sources);
  }

  /**
   * Добавить источники без диалога. Тем же набором умолчаний, что и при
   * drag&drop: каталог из настроек, раскладка Original.
   */
  async function addDirectly(sources: TorrentSource[]): Promise<void> {
    let added = 0;
    const problems: string[] = [];
    for (const source of sources) {
      try {
        await api().addTorrent(source, {
          savePath: null,
          files: null,
          contentLayout: "original",
          rememberLastSavePath: false,
        });
        added += 1;
      } catch (reason) {
        problems.push(messageOf(reason));
      }
    }
    if (added > 0) {
      toaster.push(
        "success",
        added === 1 ? "Торрент добавлен" : `Добавлено: ${added}`,
        "Загрузка начнётся автоматически",
      );
    }
    for (const problem of problems) {
      toaster.push("error", "Торрент не добавлен", problem);
    }
  }

  async function pasteFromClipboard(): Promise<void> {
    let text = "";
    try {
      text = (await navigator.clipboard.readText()).trim();
    } catch {
      await openAdd();
      return;
    }
    await openAdd(isMagnetLink(text) ? { kind: "magnet", link: text } : null);
  }

  // --- Внешние источники и выход (1.4) -------------------------------------

  /**
   * .torrent/magnet, открытый из проводника (или переданный вторым экземпляром):
   * забираем источник один раз и показываем обычный диалог добавления.
   */
  async function consumeOpenRequest(): Promise<void> {
    if (tornDown) {
      return;
    }
    try {
      const raw = await api().takeOpenRequest();
      if (!raw || tornDown) {
        return;
      }
      await openAdd(sourceFromText(raw));
    } catch (reason) {
      fail(reason, "Не удалось открыть торрент");
    }
  }

  /** Полное завершение процесса (кнопка «Выход» в сайдбаре). */
  async function quitApp(): Promise<void> {
    try {
      await api().quitApp();
    } catch (reason) {
      fail(reason, "Не удалось завершить приложение");
    }
  }

  // --- Настройки и тема ---------------------------------------------------

  /** Запоминает состояние обновления и показывает/прячет значок в сайдбаре. */
  function applyUpdateState(next: UpdateStateDto): void {
    updateState = next;
    sidebar.setUpdate(next.available);
  }

  /**
   * Проверяет обновления, если авто-проверка включена.
   *
   * Фоновый цикл в Rust делает то же самое, но с задержкой на старте; здесь
   * проверка нужна, чтобы значок появился сразу после запуска. Ошибки сети
   * не показываем: обновления — не критичная функция.
   */
  function refreshUpdateCheck(autoUpdate: boolean): void {
    if (!autoUpdate) {
      updateState = null;
      sidebar.setUpdate(null);
      return;
    }
    void api()
      .checkUpdate()
      .then(applyUpdateState)
      .catch(() => {
        // Нет сети или GitHub недоступен — значок просто не появится.
      });
  }

  /** Окно «Обновление Torrenta» с кнопкой установки и прогрессом. */
  function openUpdateDialog(): void {
    const current = updateState;
    const engineApi = engine;
    if (!current || current.available === null || !engineApi) {
      return;
    }
    if (unsubscribeUpdateProgress) {
      unsubscribeUpdateProgress();
      unsubscribeUpdateProgress = null;
    }
    modals.openUpdate(current, {
      onInstall: () => engineApi.installUpdate(),
      onOpenPage: (url) => void engineApi.openExternal(url),
      subscribeProgress: async (listener) => {
        unsubscribeUpdateProgress = await engineApi.subscribeUpdateProgress(listener);
        return () => {
          unsubscribeUpdateProgress?.();
          unsubscribeUpdateProgress = null;
        };
      },
    });
  }

  async function openSettings(): Promise<void> {
    try {
      // set_settings — полная замена DTO: всегда отправляем все поля,
      // а auto_shutdown берём из живого состояния, чтобы не снять таймер.
      const settings: SettingsDto = { ...(await api().getSettings()), auto_shutdown: autoState.enabled };
      modals.openSettings(settings, {
        onSave: async (next) => {
          next.auto_shutdown = autoState.enabled;
          const saved = await api().saveSettings(next);
          // set_settings возвращает актуальный DTO: сразу обновляем настройки
          // в сторе, чтобы новые поля (1.5) не ждали следующего тика движка.
          const payload = state().payload;
          if (payload) {
            store.patch({ payload: { ...payload, settings: saved } });
          }
          const theme: Theme = saved.theme === "light" ? "light" : "dark";
          if (theme !== state().theme) {
            applyTheme(theme);
            persistTheme(theme);
            store.patch({ theme });
          }
          toaster.push("success", "Настройки сохранены");
        },
        onBrowseDir: () => api().pickDownloadDir(),
        onPickWatchDir: () => api().pickWatchDir(),
      });
    } catch (reason) {
      fail(reason, "Настройки недоступны");
    }
  }

  function toggleTheme(): void {
    const next: Theme = state().theme === "dark" ? "light" : "dark";
    applyTheme(next);
    persistTheme(next);
    store.patch({ theme: next });
    const payload = state().payload;
    if (payload) {
      void api()
        .saveSettings({ ...payload.settings, auto_shutdown: autoState.enabled, theme: next })
        .catch(() => {
          // Тема применена локально; отказ движка не должен ломать переключатель.
        });
    }
  }

  // --- Автовыключение (контракт 4.2) --------------------------------------

  function applyAutoShutdown(next: AutoShutdownState): void {
    autoState = next;
    statusbar.setAutoShutdown(next);
  }

  async function toggleAutoShutdown(enabled: boolean): Promise<void> {
    try {
      const next = await api().setAutoShutdown(enabled);
      applyAutoShutdown(next);
      toaster.push(
        "info",
        enabled ? "Автовыключение включено" : "Автовыключение выключено",
        enabled ? "Компьютер выключится после завершения всех загрузок" : "Компьютер не будет выключен",
      );
    } catch (reason) {
      fail(reason, "Не удалось изменить автовыключение");
    }
  }

  async function cancelAutoShutdown(): Promise<void> {
    try {
      applyAutoShutdown(await api().cancelAutoShutdown());
      toaster.push("info", "Выключение отменено", "Компьютер останется включённым");
    } catch (reason) {
      fail(reason, "Не удалось отменить выключение");
    }
  }

  // --- Действия над торрентом ---------------------------------------------

  async function togglePause(id: number): Promise<void> {
    const torrent = findTorrent(state(), id);
    if (!torrent) {
      return;
    }
    try {
      if (isActiveState(torrent.state)) {
        await api().pause(id);
      } else {
        await api().resume(id);
      }
    } catch (reason) {
      fail(reason, "Не удалось изменить состояние");
    }
  }

  async function toggleAll(): Promise<void> {
    const payload = state().payload;
    if (!payload) {
      return;
    }
    const running = activeCount(payload.torrents) > 0;
    try {
      if (running) {
        await api().pauseAll();
        toaster.push("info", "Все загрузки приостановлены");
      } else {
        await api().resumeAll();
        toaster.push("info", "Все загрузки возобновлены");
      }
    } catch (reason) {
      fail(reason);
    }
  }

  function openDetails(id: number): void {
    if (state().selectedId !== id || !state().detailsOpen) {
      store.patch({ selectedId: id, detailsOpen: true });
    }
  }

  function removeTorrent(id: number): void {
    const torrent = findTorrent(state(), id);
    if (!torrent) {
      return;
    }
    modals.confirmRemove(torrent.name, async (deleteFiles) => {
      try {
        await api().remove(id, deleteFiles);
        toaster.push(
          "success",
          "Торрент удалён",
          deleteFiles ? `${torrent.name} — вместе с файлами` : torrent.name,
        );
      } catch (reason) {
        // Отказ движка (занятый файл, нет прав, уже удалён) раньше уходил в
        // необработанный rejection: модалка закрыта, тоста нет, причина
        // неизвестна.
        fail(reason, "Не удалось удалить торрент");
      }
    });
  }

  function revealTorrent(id: number): void {
    void api()
      .revealTorrent(id)
      .catch((reason: unknown) => fail(reason, "Не удалось открыть каталог"));
  }

  function openExternal(url: string): void {
    void api()
      .openExternal(url)
      .catch((reason: unknown) => fail(reason, "Ссылка недоступна"));
  }

  async function setLimits(id: number, downKib: number, upKib: number): Promise<void> {
    try {
      await api().setTorrentLimits(id, downKib, upKib);
    } catch (reason) {
      fail(reason, "Не удалось изменить ограничение скорости");
    }
  }

  function recheckTorrent(id: number): void {
    void api()
      .recheckTorrent(id)
      .catch((reason: unknown) => fail(reason, "Не удалось перепроверить файлы"));
  }

  async function changeFilePriorities(id: number, priorities: FilePriority[]): Promise<void> {
    try {
      await api().setFilePriorities(id, priorities);
    } catch (reason) {
      fail(reason, "Не удалось изменить приоритет файлов");
      throw reason;
    }
  }

  // 1.7: трекеры и последовательная загрузка — ошибки показываем тостом и
  // возвращаем промис, чтобы панель вернула переключатель в прежнее положение.
  async function reannounceTrackers(id: number): Promise<void> {
    try {
      await api().reannounceTorrent(id);
    } catch (reason) {
      fail(reason, "Не удалось обновить трекеры");
      throw reason;
    }
  }

  async function changeSequential(id: number, enabled: boolean): Promise<void> {
    try {
      await api().setTorrentSequential(id, enabled);
    } catch (reason) {
      fail(reason, "Не удалось изменить режим загрузки");
      throw reason;
    }
  }

  function contextMenu(torrent: TorrentSnapshot, anchor: ContextAnchor): void {
    const checking = torrent.state === "checking";
    // Во время перепроверки торрент не на паузе, поэтому пункт остаётся «Пауза» —
    // просто недоступный: движок не принимает паузу во время проверки.
    const active = isActiveState(torrent.state) || checking;
    openMenu(anchor, [
      {
        label: active ? "Пауза" : "Возобновить",
        icon: active ? "pause" : "play",
        disabled: checking,
        onSelect: () => void togglePause(torrent.id),
      },
      {
        label: "Подробности",
        icon: "info",
        onSelect: () => openDetails(torrent.id),
      },
      {
        label: "Перепроверить файлы",
        icon: "refresh",
        disabled: checking,
        onSelect: () => recheckTorrent(torrent.id),
      },
      {
        label: "Ограничить скорость",
        icon: "clock",
        separatorBefore: true,
        children: limitItems(torrent.down_limit_kib, (value) => {
          void setLimits(torrent.id, value, torrent.up_limit_kib);
        }),
      },
      {
        label: "Открыть папку торрента",
        icon: "folderOpen",
        separatorBefore: true,
        onSelect: () => revealTorrent(torrent.id),
      },
      {
        label: "Удалить торрент",
        icon: "trash",
        danger: true,
        separatorBefore: true,
        onSelect: () => removeTorrent(torrent.id),
      },
    ]);
  }

  // --- Сборка интерфейса --------------------------------------------------

  const sidebar = createSidebar(sidebarMount, {
    onFilter: (filter: FilterKey) => store.patch({ filter }),
    onToggleTheme: toggleTheme,
    onOpenSettings: () => void openSettings(),
    onOpenUpdate: () => openUpdateDialog(),
    onToggleAll: () => void toggleAll(),
    onQuit: () => void quitApp(),
  });

  const list: TorrentList = createList(listMount, {
    onSelect: (id) => {
      // Выбор строки — только подсветка; панель открывается отдельно (4.5).
      store.patch({ selectedId: id });
    },
    onOpen: (id) => openDetails(id),
    onPauseToggle: (id) => void togglePause(id),
    onContextMenu: (id, anchor) => {
      const torrent = findTorrent(state(), id);
      if (torrent) {
        contextMenu(torrent, anchor);
      }
    },
    onAdd: () => void openAdd(),
    onQuery: (query) => store.patch({ query }),
    onClearFilters: () => store.patch({ filter: "all", query: "" }),
    onRetry: () => void bootstrap(),
  });

  const details: DetailsPanel = createDetails(detailsMount, {
    onClose: () => store.patch({ detailsOpen: false }),
    onPauseToggle: (id) => void togglePause(id),
    onReveal: (id) => revealTorrent(id),
    onRemove: (id) => removeTorrent(id),
    onOpenExternal: (url) => openExternal(url),
    onFilePriorities: (id, priorities) => changeFilePriorities(id, priorities),
    onReannounce: (id) => reannounceTrackers(id),
    onSequentialChange: (id, enabled) => changeSequential(id, enabled),
    // Редактор трекеров живёт в modals.ts (frontend-p1); сам он сохраняет
    // список через `set_torrent_trackers` и заодно просит reannounce.
    onEditTrackers: (id) => modals.openTrackerEditor(id),
  });

  const statusbar = createStatusbar(statusbarMount, {
    onToggleAutoShutdown: (enabled) => void toggleAutoShutdown(enabled),
    onCancelAutoShutdown: () => void cancelAutoShutdown(),
  });

  // Переходы состояний для уведомлений: первый payload — не событие.
  let previousStates = new Map<number, TorrentState>();
  let notifiedPayload: AppPayload | null = null;
  // «Загрузка завершена» показываем один раз на торрент: после паузы и
  // возобновления сид снова становится `Seeding`, уведомлять не о чем.
  const announcedFinished = new Set<number>();

  function notifyTransitions(payload: AppPayload): void {
    if (notifiedPayload === payload) {
      return;
    }
    const next = new Map<number, TorrentState>();
    for (const torrent of payload.torrents) {
      next.set(torrent.id, torrent.state);
      const before = previousStates.get(torrent.id);
      if (before === undefined || before === torrent.state) {
        continue;
      }
      // Готовый торрент движок держит в `Seeding`, если данные раздаются, и
      // только выключает раздачу — в `Completed`. Раньше ждали именно
      // `completed`, поэтому уведомление не приходило почти никогда.
      const finished = torrent.state === "completed" || torrent.state === "seeding";
      if (finished && !announcedFinished.has(torrent.id)) {
        announcedFinished.add(torrent.id);
        toaster.push("success", "Загрузка завершена", torrent.name);
      } else if (torrent.state === "error") {
        toaster.push("error", "Ошибка загрузки", torrent.error ?? torrent.name);
      }
    }
    previousStates = next;
    notifiedPayload = payload;
  }

  store.subscribe((current) => {
    sidebar.update(current);
    list.update(current);
    details.update(current);
    statusbar.update(current);
    setDetailsOpen(current.detailsOpen);
    if (current.payload) {
      notifyTransitions(current.payload);
    }
  });

  document.addEventListener("keydown", (event) => {
    if (modals.isOpen()) {
      return;
    }
    if (event.key === "Escape") {
      // Модалка гасит Escape через preventDefault (stopPropagation не глушит
      // соседние обработчики на том же узле): иначе Esc закрывал бы ещё и панель.
      if (event.defaultPrevented) {
        return;
      }
      // Меню/подменю закрывает свой обработчик; здесь — только панель и выбор.
      if (closeMenu()) {
        return;
      }
      if (state().detailsOpen) {
        store.patch({ detailsOpen: false });
        return;
      }
      if (state().selectedId !== null) {
        store.patch({ selectedId: null });
      }
      return;
    }
    const mod = event.ctrlKey || event.metaKey;
    const key = event.key.toLowerCase();
    if (mod && key === "o") {
      event.preventDefault();
      void openAdd();
      return;
    }
    if (mod && event.key === ",") {
      event.preventDefault();
      void openSettings();
      return;
    }
    if (mod && key === "v") {
      const target = event.target;
      if (target instanceof HTMLElement && (target.isContentEditable || /^(input|textarea)$/i.test(target.tagName))) {
        return;
      }
      void pasteFromClipboard();
      return;
    }
    if (event.key === "/" && !mod) {
      const target = event.target;
      if (target instanceof HTMLElement && /^(input|textarea|select)$/i.test(target.tagName)) {
        return;
      }
      event.preventDefault();
      list.focusSearch();
    }
  });

  let bootstrapAttempts = 0;

  async function bootstrap(): Promise<void> {
    bootstrapAttempts += 1;
    if (!engine) {
      try {
        engine = await createEngineApi();
        store.patch({ mode: engine.mode });
      } catch (reason) {
        store.patch({ fatalError: `Не удалось подключить движок: ${messageOf(reason)}` });
        return;
      }
    }
    const engineApi = engine;
    try {
      const payload = await engineApi.init();
      store.hydrate(payload);
      if (unsubscribe) {
        unsubscribe();
        unsubscribe = null;
      }
      unsubscribe = await engineApi.subscribe((next) => {
        if (!tornDown) {
          store.setPayload(next);
        }
      });
      if (unsubscribeAuto) {
        unsubscribeAuto();
        unsubscribeAuto = null;
      }
      unsubscribeAuto = await engineApi.subscribeAutoShutdown((next) => {
        if (!tornDown) {
          applyAutoShutdown(next);
        }
      });
      void engineApi.getAutoShutdown().then(applyAutoShutdown, () => {
        // Состояние автовыключения необязательно для работы интерфейса.
      });
      if (unsubscribeOpen) {
        unsubscribeOpen();
        unsubscribeOpen = null;
      }
      unsubscribeOpen = await engineApi.subscribeOpenRequest(() => {
        if (!tornDown) {
          void consumeOpenRequest();
        }
      });
      // Источник, переданный при первом запуске, мог появиться до подписки —
      // событие к этому моменту уже ушло в пустоту, поэтому забираем сразу.
      void consumeOpenRequest();
      // 1.9: обновления. Подписка на событие фоновой проверки плюс одна проверка
      // сразу при старте, чтобы значок не ждал десяти секунд.
      if (unsubscribeUpdate) {
        unsubscribeUpdate();
        unsubscribeUpdate = null;
      }
      unsubscribeUpdate = await engineApi.subscribeUpdateAvailable((next) => {
        if (!tornDown) {
          applyUpdateState(next);
        }
      });
      refreshUpdateCheck(payload.settings.auto_update ?? true);
      if (!stopDrop) {
        stopDrop = engineApi.bindFileDrop({
          onEnter: () => {
            dropOverlay.hidden = false;
          },
          onLeave: () => {
            dropOverlay.hidden = true;
          },
          onDrop: (sources) => {
            dropOverlay.hidden = true;
            void addSources(sources);
          },
        });
      }
      if (store.state.selectedId === null && payload.torrents.length > 0) {
        store.patch({ selectedId: payload.torrents[0].id });
      }
    } catch (reason) {
      store.patch({ fatalError: `Движок не ответил: ${messageOf(reason)}` });
      if (bootstrapAttempts === 1) {
        toaster.push("error", "Нет связи с движком", messageOf(reason));
      }
    }
  }

  window.addEventListener("beforeunload", () => {
    tornDown = true;
    unsubscribe?.();
    unsubscribeAuto?.();
    unsubscribeOpen?.();
    unsubscribeUpdate?.();
    unsubscribeUpdateProgress?.();
    stopDrop?.();
  });

  void bootstrap();
}
