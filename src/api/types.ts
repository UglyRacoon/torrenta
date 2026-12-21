/** DTO движка. Имена полей повторяют serde-представление Rust как есть. */

export type TorrentState =
  | "queued"
  | "metadata"
  | "downloading"
  | "seeding"
  | "paused"
  | "completed"
  | "checking"
  | "error";

/**
 * Приоритет файла (1.3). Не скачивать = "skip": такой файл не входит
 * в wanted_bytes, поэтому selected всегда равен `priority !== "skip"`.
 */
export type FilePriority = "skip" | "low" | "normal" | "high";

/** Файл внутри торрента. selected — выбран ли файл для скачивания. */
export interface FileView {
  path: string;
  length: number;
  downloaded: number;
  selected: boolean;
  priority: FilePriority;
}

export interface PeerView {
  addr: string;
  client: string;
  down_rate: number;
  up_rate: number;
  progress: number;
  is_seed: boolean;
}

export interface TorrentSnapshot {
  id: number;
  name: string;
  info_hash: string;
  state: TorrentState;
  error: string | null;
  /** Полный размер торрента, не зависит от выбранных файлов. */
  total_bytes: number;
  /** Размер только выбранных файлов — база для прогресса. */
  wanted_bytes: number;
  downloaded_bytes: number;
  /**
   * Сколько байт осталось скачать по выбранным файлам (0 — загрузка готова).
   *
   * Считает движок. Считать остаток на месте как `wanted_bytes -
   * downloaded_bytes` нельзя: `downloaded_bytes` — это всё, что пришло из сети,
   * включая байты файлов с приоритетом «не скачивать», поэтому разность врёт и
   * умеет уходить в минус.
   */
  remaining_bytes: number;
  uploaded_bytes: number;
  progress: number;
  piece_count: number;
  piece_length: number;
  pieces_have: number;
  peers_connected: number;
  peers_known: number;
  /**
   * Сиды во всём рое по данным трекера (`complete`). Это мировой размер роя,
   * а не число наших сокетов: он не ограничен лимитом подключений.
   * 0 — трекер ещё не ответил (UDP-трекеры, ожидание анонса).
   */
  swarm_seeds: number;
  /**
   * Личеры во всём рое по данным трекера (`incomplete`).
   * 0 — трекер ещё не ответил, то же правило, что у `swarm_seeds`.
   */
  swarm_leechers: number;
  down_rate: number;
  up_rate: number;
  /** 0 — без ограничения. */
  down_limit_kib: number;
  /** 0 — без ограничения. */
  up_limit_kib: number;
  eta_seconds: number | null;
  /**
   * Соотношение отдано/скачано (1.6): 0.0, если скачано ещё ничего.
   * Считается движком, поэтому NaN здесь не бывает.
   */
  /** Отдано/скачано; `null` — бесконечность (данные уже были на диске). */
  seed_ratio: number | null;
  /** Сработал лимит раздачи (1.6): торрент остановлен и ждёт ручного возобновления. */
  seed_limit_reached: boolean;
  /** Последовательная загрузка (1.7): куски качаются по порядку, а не вразброс. */
  sequential: boolean;
  save_path: string;
  added_at: number;
  files: FileView[];
  trackers: string[];
  /** Статус каждого трекера в том же порядке, что и `trackers`. */
  tracker_status?: TrackerStatus[];
  peers: PeerView[];
}

/** Итог последней попытки объявиться на трекере. */
export type TrackerHealthState = "unknown" | "ok" | "error";

export interface TrackerStatus {
  url: string;
  state: TrackerHealthState;
  /** Причина последней ошибки (DNS, нет IPv6, таймаут, HTTP-код). */
  message: string | null;
  peers: number;
  consecutive_failures: number;
}

export interface GlobalTotals {
  torrents: number;
  active: number;
  down_rate: number;
  up_rate: number;
  downloaded_bytes: number;
  uploaded_bytes: number;
}

export interface SettingsDto {
  download_dir: string;
  max_peers: number;
  /** Общий лимит соединений с пирами на весь клиент (1..=2000). */
  global_max_connections: number;
  /** Темп новых исходящих подключений на весь клиент, попыток/с (1..=100). */
  connection_speed: number;
  download_limit_kib: number;
  upload_limit_kib: number;
  listen_port: number;
  seed_after_complete: boolean;
  auto_shutdown: boolean;
  /** Автозапуск при входе в Windows (1.2). */
  autostart: boolean;
  /** Запуск свёрнутым в трей (1.2). */
  start_minimized: boolean;
  /** Крестик окна сворачивает в трей, а не закрывает приложение (1.2). */
  close_to_tray: boolean;
  /** Сколько торрентов одновременно скачивать (1.3); 0 — без ограничения. */
  max_active_downloads: number;
  /** Сколько торрентов одновременно раздавать (1.3); 0 — без ограничения. */
  max_active_seeds: number;
  /** Папка наблюдения (1.5): новые .torrent из неё добавляются автоматически. */
  watch_dir: string;
  /** Показывать уведомление о завершении загрузки (1.5). */
  notify_on_complete: boolean;
  /** Восстанавливать список торрентов при запуске (1.5). */
  restore_session: boolean;
  /** Искать пиров через DHT без трекера, BEP 5 (1.6). */
  dht: boolean;
  /** Обмениваться адресами пиров с соседями, BEP 11 (1.6). */
  pex: boolean;
  /** UDP-порт DHT (1.6); 0 — выбрать свободный автоматически. */
  dht_port: number;
  /** Прокси (1.6): пусто — выключен, иначе socks5://host:port или http(s)://host:port. */
  proxy: string;
  /** Пробрасывать порт на роутере через UPnP/NAT-PMP (1.6). */
  port_mapping: boolean;
  /** Качать данные по HTTP из url-list в .torrent, BEP 19 (1.6). */
  web_seeds: boolean;
  /** Останавливать раздачу при ratio ≥ N (1.6); 0 — без ограничения. */
  seed_ratio_limit: number;
  /** Останавливать раздачу через N минут (1.6); 0 — без ограничения. */
  seed_time_limit_min: number;
  /** Связывать файлы .torrent с Torrenta и чинить привязку при старте (1.7, §4.5). */
  associate_files: boolean;
  /** Автоматически проверять обновления и показывать значок (1.9). */
  auto_update: boolean;
  /** Раскладка файлов для новых торрентов (1.10). */
  content_layout: ContentLayout;
  /** Шифрование соединений с пирами (1.9). */
  encryption: EncryptionMode;
  /** Использовать uTP (BEP 29) как второй транспорт (1.9). */
  utp: boolean;
  /** История каталогов загрузки для диалога добавления (1.10). */
  save_path_history: string[];
  /** Сколько путей помнить (0 — история выключена, максимум 99). */
  save_path_history_length: number;
  /** Подставлять последний каталог вместо каталога по умолчанию. */
  remember_last_save_path: boolean;
  /** Новые торренты качать последовательно — куски по порядку (1.7). */
  sequential: boolean;
  /** Расписание скорости включено (1.7). */
  schedule_enabled: boolean;
  /** Начало окна расписания, минуты от полуночи 0..1439 (1.7). */
  schedule_from_min: number;
  /** Конец окна расписания, минуты от полуночи 0..1439 (1.7); меньше начала — окно через полночь. */
  schedule_to_min: number;
  /** Лимит приёма внутри окна, КиБ/с (1.7); 0 — без ограничения. */
  schedule_download_limit_kib: number;
  /** Лимит отдачи внутри окна, КиБ/с (1.7); 0 — без ограничения. */
  schedule_upload_limit_kib: number;
  theme: ThemeName;
}

/**
 * Срез состояния движка для окна «Диагностика» (1.7).
 * Поля идут в порядке контракта §1.5; все значения — как их отдаёт движок.
 */
export interface DiagnosticsDto {
  listen_port: number;
  dht: boolean;
  dht_port: number;
  dht_nodes: number;
  pex: boolean;
  web_seeds: boolean;
  /** Включённый прокси в виде socks5://host:port; null — выключен. */
  proxy: string | null;
  port_mapping: boolean;
  /** Внешний адрес, полученный пробросом; null — проброс не удался. */
  mapped_external: string | null;
  schedule_enabled: boolean;
  schedule_from_min: number;
  schedule_to_min: number;
  /** Действует ли окно расписания прямо сейчас. */
  schedule_active: boolean;
  download_limit_kib: number;
  upload_limit_kib: number;
  sequential: boolean;
  torrents: number;
  active: number;
  peers: number;
  /** Установленных соединений по глобальному счётчику. */
  connections: number;
  /** Исходящих попыток подключения в процессе. */
  connecting: number;
  global_max_connections: number;
  connection_speed: number;
  /** Фактических попыток подключения за последнюю секунду. */
  dial_attempts_per_sec: number;
  dial_attempts_total: number;
  /** Суммарная длина очередей кандидатов на подключение. */
  pending_candidates: number;
  download_bps: number;
  upload_bps: number;
  uptime_secs: number;
}

/**
 * Состояние привязки файлов `.torrent` к Torrenta (1.7, §4.5).
 * Внимание: ключи этого DTO — camelCase (`isOwner`), так договорились с
 * бэкендом; у остальных DTO snake_case.
 */
export interface AssociationDto {
  /** ProgId текущего обработчика `.torrent` (null — привязки нет). */
  handler: string | null;
  /** Команда открытия текущего обработчика. */
  command: string | null;
  /** Текущий exe Torrenta открывает `.torrent`. */
  isOwner: boolean;
  /** Привязка была (пере)записана в этом вызове. */
  repaired: boolean;
  /** Пояснение для интерфейса (чужая программа, вне Windows, что не удалось). */
  message: string | null;
  /** Платформа поддерживает ассоциации (Windows); иначе причина в `message`. */
  available: boolean;
}

/** Портативный режим (1.7): данные рядом с исполняемым файлом. */
export interface PortableInfoDto {
  portable: boolean;
  data_dir: string;
}

/**
 * Состояние проверки обновлений.
 *
 * С 1.9 канал — GitHub Releases: приложение сравнивает свою версию с последним
 * релизом и, если появилась новая, предлагает скачать установщик оттуда же.
 * `configured` остался для совместимости и сейчас всегда `true`.
 */
export interface UpdateStateDto {
  configured: boolean;
  current_version: string;
  /** Версия, которая доступна для скачивания; null — обновлений нет. */
  available: string | null;
  message: string | null;
  /** Страница релиза в браузере. */
  page_url: string | null;
  /** Прямая ссылка на установщик (только github.com). */
  asset_url: string | null;
  /** Размер установщика в байтах (0 — неизвестен). */
  asset_size: number;
  /** Краткое описание релиза. */
  notes: string | null;
}

/** Прогресс скачивания установщика обновления (1.9). */
export interface UpdateProgressDto {
  received: number;
  total: number;
  /** Процент 0..100; null — размер неизвестен. */
  percent: number | null;
}

export interface AppInfoDto {
  name: string;
  version: string;
  engine: string;
  listen_port: number;
  platform: string;
}

export interface AppPayload {
  torrents: TorrentSnapshot[];
  totals: GlobalTotals;
  settings: SettingsDto;
  app: AppInfoDto;
}

export type EngineMode = "tauri" | "mock";

export type FilterKey = "all" | "downloading" | "seeding" | "paused" | "completed";

export type SortKey = "added" | "name" | "progress" | "speed" | "size";

export type ThemeName = "dark" | "light";

export type ToastKind = "info" | "success" | "warning" | "error";

/**
 * Источник торрента: путь к .torrent или magnet-ссылка.
 * В демо-режиме вместо пути приходит имя выбранного файла.
 */
export type TorrentSource =
  | { kind: "path"; path: string }
  | { kind: "magnet"; link: string };

/** Предпросмотр до добавления: имя, размер, хеш и список файлов. */
export interface PreviewFile {
  index: number;
  path: string;
  length: number;
}

export interface TorrentPreview {
  name: string;
  info_hash: string;
  total_bytes: number;
  piece_length: number;
  piece_count: number;
  files: PreviewFile[];
  trackers: string[];
}

export interface AddOptions {
  /** Каталог сохранения; null — каталог по умолчанию из настроек. */
  savePath: string | null;
  /** Индексы выбранных файлов; null — все файлы. */
  files: number[] | null;
  /** Раскладка файлов внутри каталога загрузки (1.10, как в qBittorrent). */
  contentLayout: ContentLayout;
  /** Запомнить путь как последний использованный. */
  rememberLastSavePath: boolean;
}

/**
 * Раскладка файлов торрента внутри каталога загрузки.
 *
 * Повторяет `TorrentContentLayout` из qBittorrent: `original` — как в раздаче
 * (у многофайлового торрента есть папка с его именем), `subfolder` — всегда
 * отдельная папка, `no_subfolder` — файлы лежат прямо в каталоге загрузки.
 */
export type ContentLayout = "original" | "subfolder" | "no_subfolder";

/**
 * Шифрование соединений с пирами (MSE/PE).
 *
 * `preferred` — сначала пробуем шифрование, при неудаче откатываемся на
 * открытое соединение (так работает qBittorrent по умолчанию);
 * `required` — только шифрованные; `disabled` — только открытые.
 */
export type EncryptionMode = "disabled" | "preferred" | "required";

export interface AddResult {
  id: number;
  name: string;
}

/** Незавершённая загрузка, которая мешает автовыключению. */
export interface AutoShutdownBlocker {
  id: number;
  name: string;
  reason: string;
}

/** Состояние автовыключения: включено ли, сколько секунд осталось и что мешает. */
export interface AutoShutdownState {
  enabled: boolean;
  pending_seconds: number | null;
  blockers?: AutoShutdownBlocker[];
  error?: string | null;
}

export const NO_LIMIT = 0;

/** Ступени ограничения скорости в КиБ/с — общие для настроек и меню торрента. */
export const SPEED_STEPS: number[] = [NO_LIMIT, 64, 256, 1024, 4096];
