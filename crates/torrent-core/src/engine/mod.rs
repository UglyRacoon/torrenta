//! Движок торрент-клиента: менеджер торрентов, статистика и события.
//!
//! Слой собран из трёх частей:
//!
//! * `engine::mod` — [`TorrentManager`], [`EngineConfig`], DTO снимков,
//!   [`Stats`] и общие вспомогательные функции;
//! * `engine::torrent` — [`Runtime`] одного торрента: циклы трекеров,
//!   кондуктор подключений, приём/отдача кусков, проверка SHA-1;
//! * `engine::peer` — одна TCP-сессия с пиром (handshake, wire-протокол,
//!   `ut_metadata` для magnet-ссылок).
//!
//! Все блокирующие операции (хэширование, диск) выполняются вне мьютексов,
//! снимки состояния читают только атомики и короткие `RwLock`.

pub(crate) mod peer;
pub(crate) mod torrent;

use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::broadcast;

pub(crate) use torrent::{Env, SharedLimiters};

use crate::magnet::Magnet;
use crate::metainfo::{FileEntry, InfoHash, Metainfo};
use crate::peerid;
use crate::port_map::{MappingProtocol, PortMapping};
pub(crate) use crate::selection::{effective_limit, Selection};
use crate::tracker::{self, AnnounceEvent, AnnounceRequest};
use crate::wire::Handshake;

/// Сколько байт в блоке запроса (`request`/`piece`).
pub(crate) const BLOCK_SIZE: u32 = 16 * 1024;
/// Стартовое число одновременно «в полёте» блоков у одного пира.
///
/// Окно не константа: оно растёт, пока пир отдаёт блоки без потерь, и
/// сжимается при таймаутах или `Choke`. Фиксированные 24 блока при задержке
/// 100 мс дают потолок ~4 МиБ/с на соединение — меньше, чем отдаёт хороший сид.
pub(crate) const REQUEST_WINDOW: usize = 32;
/// Нижняя граница окна запросов: даже на плохом соединении держим запас,
/// чтобы не уйти в режим «блок за RTT».
pub(crate) const REQUEST_WINDOW_MIN: usize = 8;
/// Верхняя граница окна запросов (BDP большого канала).
pub(crate) const REQUEST_WINDOW_MAX: usize = 512;
/// Сколько пиров просим у трекера в одном объявлении.
///
/// Было 50 — ровно столько же, сколько разрешено подключать, поэтому рой
/// казался маленьким даже там, где у qBittorrent сотни сидов: трекер отдавал
/// первую горстку и мы в неё упирались. Просим с запасом, лишние адреса
/// оседают в очереди кандидатов и подключаются по мере освобождения мест.
pub(crate) const ANNOUNCE_NUM_WANT: u32 = 50;
/// Период тика статистики.
/// Сколько входящих рукопожатий обслуживаем одновременно.
///
/// Лимит пиров действует уже после обмена handshake, поэтому без этого
/// счётчика поток чужих TCP-подключений успевал занять память и задачи.
const INCOMING_HANDSHAKES: usize = 64;

const STATS_TICK: Duration = Duration::from_millis(500);
/// Сколько отсчётов скорости показываем в UI (16 × 500 мс = 8 секунд).
///
/// Одно значение EMA (как было до 1.7.1) помнит только два отсчёта: один тик
/// без данных ронял цифру на 40 %, и она дёргалась между соседними кадрами.
/// Среднее по окну из [`RATE_WINDOW`] отсчётов гасит такие выбросы, но всё
/// ещё реагирует на реальное изменение скорости за пару секунд.
const RATE_WINDOW: usize = 16;
/// Сколько отсчётов копим для оценки остатка (60 × 500 мс = 30 секунд).
///
/// ETA считается по длинному окну: короткое окно даёт красивую цифру в
/// текущей скорости, но «осталось 40 минут» на нём превращается в «3 часа»
/// при первом же провале — а пользователю нужен прогноз, а не мгновенность.
const ETA_WINDOW: usize = 60;
/// Как часто пересчитывается ETA (снимок состояния запрашивается чаще).
const ETA_REFRESH: Duration = Duration::from_secs(1);
/// Ниже этой скорости ETA не считается — прогноз был бы фантастикой.
const ETA_MIN_RATE: f64 = 2.0 * 1024.0;
/// Разрыв между тиками больше этого считаем «процесс стоял» (сон, заморозка).
const STALE_SAMPLE: f64 = 5.0;
/// Срок аренды проброса порта на роутере, секунды.
const PORT_MAP_LIFETIME_SECS: u32 = 3600;

// ---------------------------------------------------------------------------
// Вспомогательные функции для локов
// ---------------------------------------------------------------------------

fn rd<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn wr<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn lk<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

fn store_f64(atom: &AtomicU64, value: f64) {
    atom.store(value.to_bits(), Ordering::Relaxed);
}

fn load_f64(atom: &AtomicU64) -> f64 {
    f64::from_bits(atom.load(Ordering::Relaxed))
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Расписание ограничений скорости
// ---------------------------------------------------------------------------

/// Действующие глобальные лимиты скорости с учётом расписания.
///
/// Пересчитывается на каждом тике, но записывается только при реальном
/// изменении: торренты читают лимит при каждом запросе полосы, и лишние записи
/// им не нужны.
#[derive(Debug, Default)]
pub(crate) struct EffectiveLimits {
    down_kib: AtomicU32,
    up_kib: AtomicU32,
    schedule_active: AtomicBool,
}

impl EffectiveLimits {
    /// Действующий лимит загрузки, КиБ/с (0 — без ограничения).
    pub(crate) fn down_kib(&self) -> u32 {
        self.down_kib.load(Ordering::Relaxed)
    }

    /// Действующий лимит отдачи, КиБ/с (0 — без ограничения).
    pub(crate) fn up_kib(&self) -> u32 {
        self.up_kib.load(Ordering::Relaxed)
    }

    /// Активно ли окно расписания прямо сейчас.
    pub(crate) fn schedule_active(&self) -> bool {
        self.schedule_active.load(Ordering::Relaxed)
    }

    /// Записывает значения, только если они изменились.
    fn set(&self, down_kib: u32, up_kib: u32, schedule_active: bool) {
        if self.down_kib.load(Ordering::Relaxed) != down_kib {
            self.down_kib.store(down_kib, Ordering::Relaxed);
        }
        if self.up_kib.load(Ordering::Relaxed) != up_kib {
            self.up_kib.store(up_kib, Ordering::Relaxed);
        }
        if self.schedule_active.load(Ordering::Relaxed) != schedule_active {
            self.schedule_active
                .store(schedule_active, Ordering::Relaxed);
        }
    }
}

/// Активно ли окно расписания в минуту `minute_of_day`.
///
/// Окно может пересекать полночь: при `from > to` оно тянется через 00:00
/// (например, 23:00 → 07:00 активно с 23:00 до 06:59). Окно нулевой длины
/// (`from == to`) неактивно всегда.
fn schedule_window_active(from: u32, to: u32, minute_of_day: u32) -> bool {
    let from = from % 1440;
    let to = to % 1440;
    let minute = minute_of_day % 1440;
    if from == to {
        return false;
    }
    if from < to {
        from <= minute && minute < to
    } else {
        from <= minute || minute < to
    }
}

/// Текущие минуты от полуночи по локальному времени.
#[cfg(windows)]
fn local_minute_of_day() -> u32 {
    /// `SYSTEMTIME` из `minwinbase.h`: восемь полей `u16`.
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    extern "system" {
        /// Заполняет структуру текущим локальным временем.
        fn GetLocalTime(lp_system_time: *mut SystemTime);
    }

    let mut time = SystemTime::default();
    // SAFETY: `GetLocalTime` пишет в переданную структуру `SYSTEMTIME`, которая
    // по layout совпадает с объявленной выше (8 полей `u16`); указатель валиден,
    // структура живёт до конца функции, других обращений к ней нет.
    unsafe { GetLocalTime(&mut time) };
    u32::from(time.hour) * 60 + u32::from(time.minute)
}

/// Текущие минуты от полуночи по UTC — запасной вариант для не-Windows.
///
/// В стандартной библиотеке нет локального времени, а тянуть `chrono`/`time`
/// ради одного числа не хочется. На этих платформах расписание идёт по UTC;
/// ограничение известно и затрагивает только не-Windows сборки.
#[cfg(not(windows))]
fn local_minute_of_day() -> u32 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ((secs / 60) % 1440) as u32
}

/// Пересчитывает действующие лимиты под текущее расписание.
///
/// Вызывается на каждом тике и сразу после смены настроек.
fn update_schedule_limits(inner: &Inner) {
    let config = rd(&inner.config);
    let active = config.schedule_enabled
        && schedule_window_active(
            config.schedule_from_min,
            config.schedule_to_min,
            local_minute_of_day(),
        );
    let (down, up) = if active {
        (
            config.schedule_download_limit_kib,
            config.schedule_upload_limit_kib,
        )
    } else {
        (config.download_limit_kib, config.upload_limit_kib)
    };
    drop(config);
    inner.limits_now.set(down, up, active);
}

/// HTTP-клиент сессии, который можно пересобрать на лету.
///
/// Клиентом пользуются трекеры, magnet-запросы и web seeds. Торренты держат
/// `Arc` на слот, а не сам клиент, поэтому смена настроек (например, прокси)
/// подхватывается уже добавленными торрентами без перезапуска.
///
/// Внутри хранится `Result`: если настроенный прокси не удалось применить,
/// запросы не должны молча идти напрямую в обход прокси.
#[derive(Debug, Clone)]
pub(crate) struct HttpClient {
    inner: Arc<RwLock<Result<reqwest::Client, String>>>,
}

impl HttpClient {
    fn new(client: Result<reqwest::Client, String>) -> Self {
        HttpClient {
            inner: Arc::new(RwLock::new(client)),
        }
    }

    /// Снимок текущего клиента: `reqwest::Client` клонируется дёшево (общий пул).
    pub(crate) fn get(&self) -> Result<reqwest::Client, String> {
        rd(&self.inner).clone()
    }

    /// Подменяет клиента: новые запросы пойдут уже через него.
    fn replace(&self, client: Result<reqwest::Client, String>) {
        *wr(&self.inner) = client;
    }
}

/// Собирает HTTP-клиент под текущие настройки (в первую очередь — прокси).
fn build_http(config: &EngineConfig) -> Result<reqwest::Client, String> {
    // `.no_proxy()` отключает системные HTTP_PROXY/HTTPS_PROXY: у движка один
    // явный источник настройки прокси, и поведение не должно зависеть от
    // переменных окружения машины.
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .user_agent(peerid::client_name(&peerid::generate_peer_id()))
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(40));
    if let Some(spec) = config.proxy.as_deref() {
        let parsed = crate::proxy::ProxyConfig::parse(spec)
            .map_err(|err| format!("некорректный прокси {spec}: {err}"))?;
        let proxy = reqwest::Proxy::all(parsed.to_url())
            .map_err(|err| format!("не удалось применить прокси {spec}: {err}"))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|err| format!("не удалось создать HTTP-клиент: {err}"))
}

/// Читает ровно `buf.len()` байт с таймаутом.
pub(crate) async fn read_exact_timeout<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
    limit: Duration,
) -> std::io::Result<()> {
    match tokio::time::timeout(limit, reader.read_exact(buf)).await {
        Ok(result) => result.map(|_| ()),
        Err(_) => Err(std::io::Error::new(ErrorKind::TimedOut, "таймаут чтения")),
    }
}

// ---------------------------------------------------------------------------
// Конфигурация
// ---------------------------------------------------------------------------

/// Настройки движка, которые меняются из интерфейса.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    /// Каталог, куда по умолчанию сохраняются торренты.
    pub download_dir: PathBuf,
    /// Раскладка файлов по умолчанию для новых торрентов (1.10).
    pub content_layout: ContentLayout,
    /// Шифрование соединений с пирами (1.9).
    pub encryption: EncryptionMode,
    /// Использовать uTP (BEP 29) как второй транспорт (1.9).
    pub utp: bool,
    /// Максимум подключённых пиров на торрент.
    ///
    /// qBittorrent по умолчанию держит до 500 соединений на торрент и до 2000
    /// на клиент. Прежние 50 были главным ограничителем скорости: при 4 МиБ
    /// кусках и одном куске на пира десяток медленных пиров не давал разогнать
    /// торрент, даже если трекер отдал сотни адресов. Берём 200 как компромисс
    /// между скоростью и числом сокетов/дескрипторов.
    pub max_peers_per_torrent: usize,
    /// Общий лимит TCP-соединений с пирами на весь клиент.
    ///
    /// Держит conntrack домашнего роутера под контролем: без него 12 торрентов
    /// по 200 пиров дают до 2400 сокетов и десятки тысяч записей NAT.
    pub global_max_connections: usize,
    /// Сколько новых исходящих подключений разрешено начинать в секунду
    /// на весь клиент (глобальный token-bucket для кондукторов всех торрентов).
    pub connection_speed: usize,
    /// Ограничение скорости загрузки, КиБ/с (0 — без ограничения).
    pub download_limit_kib: u32,
    /// Ограничение скорости отдачи, КиБ/с (0 — без ограничения).
    pub upload_limit_kib: u32,
    /// Порт для входящих подключений (0 — свободный).
    pub listen_port: u16,
    /// Продолжать раздачу после завершения.
    pub seed_after_complete: bool,
    /// Сколько торрентов могут одновременно скачиваться (0 — без ограничения).
    ///
    /// Торренты сверх лимита стоят в очереди (`TorrentState::Queued`) и не
    /// занимают подключения. Скачиванием считается и ожидание метаданных.
    pub max_active_downloads: usize,
    /// Сколько торрентов могут одновременно раздаваться (0 — без ограничения).
    pub max_active_seeds: usize,
    /// Искать пиров через DHT (BEP 5).
    pub dht: bool,
    /// UDP-порт DHT (0 — выбрать свободный автоматически).
    pub dht_port: u16,
    /// Обмениваться пирами с соседями через PEX (BEP 11).
    pub pex: bool,
    /// Догружать недостающие куски с HTTP-источников (`url-list`, BEP 19).
    pub web_seeds: bool,
    /// Прокси для исходящих соединений: `socks5://user:pass@host:port`,
    /// `socks5h://…`, `http://host:port` или `https://host:port`.
    ///
    /// Прокси используют только TCP-соединения: подключения к пирам, HTTP-трекеры
    /// и web seeds. UDP-трекеры и DHT работают напрямую (у них нет туннеля), это
    /// ограничение протокола, а не недоделка.
    pub proxy: Option<String>,
    /// Пробрасывать порты на роутере по UPnP-IGD/NAT-PMP (best effort).
    pub port_mapping: bool,
    /// Остановить раздачу при ratio ≥ значения (0.0 — без ограничения).
    pub seed_ratio_limit: f64,
    /// Остановить раздачу через столько минут раздачи (0 — без ограничения).
    pub seed_time_limit_min: u32,
    /// Новые торренты качаются в порядке кусков (последовательная загрузка).
    pub sequential: bool,
    /// Расписание ограничений скорости включено.
    pub schedule_enabled: bool,
    /// Начало окна расписания, минуты от полуночи (0..=1439).
    pub schedule_from_min: u32,
    /// Конец окна расписания, минуты от полуночи (0..=1439).
    pub schedule_to_min: u32,
    /// Лимит загрузки внутри окна, КиБ/с (0 — без ограничения).
    pub schedule_download_limit_kib: u32,
    /// Лимит отдачи внутри окна, КиБ/с (0 — без ограничения).
    pub schedule_upload_limit_kib: u32,
}

/// Предел лимитов активных торрентов: больше всё равно не имеет смысла.
const MAX_ACTIVE_LIMIT: usize = 500;

/// Предел лимитов скорости из расписания, КиБ/с (1 ГиБ/с — уже «без лимита»).
const MAX_SCHEDULE_LIMIT_KIB: u32 = 1_048_576;

/// Сколько трекеров можно задать торренту вручную.
const MAX_TRACKERS: usize = 100;

/// Верхняя граница числа соединений на торрент.
///
/// Не даём выставить «бесконечно»: каждое соединение — сокет, задача tokio и
/// буфер приёма, а планировщик обходится по всем пирам на каждом тике движка.
/// 500 — примерно как `connections_limit_per_torrent` у libtorrent.
pub(crate) const MAX_PEERS_PER_TORRENT: usize = 500;
/// Верхняя граница общего лимита соединений клиента.
pub(crate) const MAX_GLOBAL_CONNECTIONS: usize = 2000;
/// Верхняя граница темпа новых исходящих подключений, шт/с.
pub(crate) const MAX_CONNECTION_SPEED: usize = 100;

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            download_dir: default_download_dir(),
            content_layout: ContentLayout::Original,
            encryption: EncryptionMode::Preferred,
            utp: true,
            max_peers_per_torrent: 100,
            global_max_connections: 400,
            connection_speed: 10,
            download_limit_kib: 0,
            upload_limit_kib: 0,
            listen_port: 0,
            seed_after_complete: true,
            max_active_downloads: 5,
            max_active_seeds: 5,
            dht: true,
            dht_port: 0,
            pex: true,
            web_seeds: true,
            proxy: None,
            port_mapping: true,
            seed_ratio_limit: 0.0,
            seed_time_limit_min: 0,
            sequential: false,
            schedule_enabled: false,
            schedule_from_min: 0,
            schedule_to_min: 0,
            schedule_download_limit_kib: 0,
            schedule_upload_limit_kib: 0,
        }
    }
}

impl EngineConfig {
    /// Приводит значения к безопасным диапазонам.
    pub(crate) fn sanitized(mut self) -> EngineConfig {
        if self.download_dir.as_os_str().is_empty() {
            self.download_dir = default_download_dir();
        }
        self.max_peers_per_torrent = self.max_peers_per_torrent.clamp(1, MAX_PEERS_PER_TORRENT);
        self.global_max_connections = self.global_max_connections.clamp(1, MAX_GLOBAL_CONNECTIONS);
        self.connection_speed = self.connection_speed.clamp(1, MAX_CONNECTION_SPEED);
        // 0 — «без ограничения», поэтому нижняя граница именно 0.
        self.max_active_downloads = self.max_active_downloads.min(MAX_ACTIVE_LIMIT);
        self.max_active_seeds = self.max_active_seeds.min(MAX_ACTIVE_LIMIT);
        // Прокси: пустая строка означает «выключено», а нерабочая спецификация не
        // должна ломать движок — просто отключаем прокси.
        self.proxy = match self.proxy.as_deref().map(str::trim) {
            Some(spec) if !spec.is_empty() && crate::proxy::ProxyConfig::parse(spec).is_ok() => {
                Some(spec.to_string())
            }
            _ => None,
        };
        // Отрицательный, бесконечный или NaN лимит раздачи — то же, что «без лимита».
        if !self.seed_ratio_limit.is_finite() || self.seed_ratio_limit < 0.0 {
            self.seed_ratio_limit = 0.0;
        }
        // Расписание: минуты считаются от полуночи, поэтому лишние сутки
        // отбрасываются, а окно нулевой длины равносильно выключенному.
        self.schedule_from_min %= 1440;
        self.schedule_to_min %= 1440;
        self.schedule_download_limit_kib =
            self.schedule_download_limit_kib.min(MAX_SCHEDULE_LIMIT_KIB);
        self.schedule_upload_limit_kib = self.schedule_upload_limit_kib.min(MAX_SCHEDULE_LIMIT_KIB);
        if self.schedule_from_min == self.schedule_to_min {
            self.schedule_enabled = false;
        }
        self
    }
}

fn default_download_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    match home {
        Some(dir) => dir.join("Downloads"),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

// ---------------------------------------------------------------------------
// DTO для интерфейса
// ---------------------------------------------------------------------------

/// Состояние торрента.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TorrentState {
    /// Ждёт слота в очереди: лимит активных торрентов исчерпан.
    Queued,
    /// Ждёт метаданные magnet-ссылки.
    Metadata,
    /// Сверяет хэши кусков на диске.
    Checking,
    Downloading,
    Seeding,
    Paused,
    Completed,
    Error,
}

/// Приоритет файла внутри торрента.
///
/// `Skip` выключает файл из загрузки, остальные уровни задают порядок, в котором
/// пикер отдаёт куски: сначала `High`, затем `Normal`, в конце `Low`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FilePriority {
    Skip,
    Low,
    #[default]
    Normal,
    High,
}

/// Раскладка файлов торрента внутри каталога загрузки.
///
/// Повторяет `TorrentContentLayout` из qBittorrent (см.
/// `src/base/bittorrent/torrentcontentlayout.h`): порядок вариантов и смысл
/// сохранены.
///
/// * [`ContentLayout::Original`] — как в раздаче: у многофайлового торрента есть
///   корневая папка с именем раздачи, у однофайлового файл лежит прямо в
///   каталоге загрузки;
/// * [`ContentLayout::Subfolder`] — всегда отдельная папка: у многофайлового
///   торрента имя раздачи, у однофайлового — имя файла без расширения;
/// * [`ContentLayout::NoSubfolder`] — без корневой папки: файлы лежат прямо в
///   каталоге загрузки, внутренние подпапки раздачи сохраняются.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentLayout {
    /// Раскладка как в торренте (по умолчанию, как у qBittorrent).
    #[default]
    Original,
    /// Всегда создавать папку под раздачу.
    Subfolder,
    /// Не создавать корневую папку.
    NoSubfolder,
}

/// Раскладка относительных путей файлов торрента.
///
/// На вход идут пути из метаинформации (у многофайлового торрента они уже без
/// корневой папки раздачи, у однофайлового — просто имя файла). Функция
/// добавляет корневую папку или убирает её в соответствии с [`ContentLayout`].
/// Сами байты на диске не меняются: пути нужны хранилищу и интерфейсу.
pub fn layout_paths(name: &str, files: &[FileEntry], layout: ContentLayout) -> Vec<String> {
    let multi = files.len() > 1;
    let root: Option<String> = match layout {
        ContentLayout::NoSubfolder => None,
        ContentLayout::Original => multi.then(|| safe_folder_name(name)),
        ContentLayout::Subfolder => Some(if multi {
            safe_folder_name(name)
        } else {
            safe_folder_name(&file_stem(name))
        }),
    };
    files
        .iter()
        .map(|file| match &root {
            Some(root) if !root.is_empty() => format!("{root}/{}", file.path),
            _ => file.path.clone(),
        })
        .collect()
}

/// Имя файла без последнего расширения (`movie.mkv` → `movie`).
fn file_stem(name: &str) -> String {
    match name.rfind('.') {
        Some(index) if index > 0 => name[..index].to_string(),
        _ => name.to_string(),
    }
}

/// Убирает опустевшие каталоги, оставшиеся после удаления файлов торрента.
///
/// Идём от глубоких уровней к `save_dir`: родитель опустеет только после
/// детей, а сама папка загрузки не удаляется никогда.
fn prune_empty_parents(save_dir: &Path, removed: &[PathBuf]) {
    for path in removed {
        let mut current = path.parent();
        while let Some(dir) = current {
            if dir == save_dir || !dir.starts_with(save_dir) {
                break;
            }
            if std::fs::remove_dir(dir).is_err() {
                // Не пусто (рядом лежат чужие файлы) — выше подниматься нет смысла.
                break;
            }
            current = dir.parent();
        }
    }
}

/// Имя папки, допустимое в Windows.
///
/// qBittorrent прогоняет такие имена через `Utils::Fs::toValidFileSystemName`;
/// здесь те же правила в минимальном виде: запрещённые символы и управляющие
/// байты заменяются пробелом, повторы схлопываются, хвостовые точки и пробелы
/// срезаются, зарезервированные имена (`CON`, `PRN`, …) получают суффикс.
fn safe_folder_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_space = false;
    for ch in name.chars() {
        let bad =
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
        let ch = if bad { ' ' } else { ch };
        if ch == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(ch);
    }
    let mut cleaned = out.trim().trim_end_matches(['.', ' ']).trim().to_string();
    if cleaned.chars().count() > 80 {
        cleaned = cleaned.chars().take(80).collect::<String>();
        cleaned = cleaned.trim_end_matches(['.', ' ']).trim().to_string();
    }
    if cleaned.is_empty() {
        return "torrent".to_string();
    }
    let upper = cleaned.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0');
    if reserved {
        format!("{cleaned}-torrent")
    } else {
        cleaned
    }
}

/// Режим шифрования соединений с пирами (MSE/PE).
///
/// Повторяет настройку «Шифрование» из qBittorrent: `Disabled` — только
/// открытые соединения, `Preferred` — сначала пробуем шифрование, при неудаче
/// откатываемся на открытое, `Required` — только шифрованные соединения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionMode {
    /// Шифрование выключено.
    Disabled,
    /// Предпочитать шифрование, но принимать и открытые соединения.
    #[default]
    Preferred,
    /// Только шифрованные соединения.
    Required,
}

impl EncryptionMode {
    /// Предлагаем ли RC4 при исходящем рукопожатии.
    pub(crate) fn provide(self) -> u32 {
        match self {
            EncryptionMode::Disabled => 0,
            EncryptionMode::Preferred => crate::mse::PROVIDE_PLAINTEXT | crate::mse::PROVIDE_RC4,
            EncryptionMode::Required => crate::mse::PROVIDE_RC4,
        }
    }

    /// Требуется ли шифрование обязательно.
    pub(crate) fn required(self) -> bool {
        matches!(self, EncryptionMode::Required)
    }
}

/// Файл внутри торрента.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileView {
    pub path: String,
    pub length: u64,
    pub downloaded: u64,
    /// Выбран ли файл к загрузке; всегда согласован с `priority != Skip`.
    pub selected: bool,
    /// Приоритет загрузки файла.
    pub priority: FilePriority,
}

/// Подключённый пир в снимке состояния.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerView {
    pub addr: String,
    pub client: String,
    pub down_rate: f64,
    pub up_rate: f64,
    pub progress: f64,
    pub is_seed: bool,
}

/// Состояние трекера для UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackerHealthState {
    /// Ещё не опрашивался.
    Unknown,
    /// Последнее объявление прошло успешно.
    Ok,
    /// Последняя попытка завершилась ошибкой.
    Error,
}

/// Статус одного трекера торрента.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerStatus {
    /// Адрес трекера.
    pub url: String,
    /// Итог последней попытки.
    pub state: TrackerHealthState,
    /// Причина последней ошибки (для человека).
    pub message: Option<String>,
    /// Сколько пиров вернул трекер в последнем успешном ответе.
    pub peers: u32,
    /// Серия неудач подряд.
    pub consecutive_failures: u32,
}

/// Полный снимок торрента для UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentSnapshot {
    pub id: u64,
    pub name: String,
    pub info_hash: String,
    pub state: TorrentState,
    pub error: Option<String>,
    pub total_bytes: u64,
    /// Сколько байт занимают выбранные файлы.
    pub wanted_bytes: u64,
    pub downloaded_bytes: u64,
    /// Сколько байт осталось скачать по выбранным файлам (0 — загрузка
    /// завершена). Считает движок: UI раньше выводил остаток как
    /// `wanted_bytes - downloaded_bytes`, но `downloaded_bytes` включает и
    /// невыбранные файлы, поэтому «осталось» могло уйти в минус.
    pub remaining_bytes: u64,
    pub uploaded_bytes: u64,
    pub progress: f64,
    pub piece_count: u32,
    pub piece_length: u32,
    pub pieces_have: u32,
    pub peers_connected: u32,
    pub peers_known: u32,
    /// Сиды в рое по данным трекера (0 — трекер не сообщил).
    ///
    /// `peers_connected`/`peers_known` — это только то, что мы сами нашли и
    /// подключили (упирается в лимит пиров), поэтому real-размер роя виден
    /// лишь здесь: у qBittorrent в том же торренте сотни сидов, а локально
    /// подключено несколько десятков.
    pub swarm_seeds: u32,
    /// Личеры в рое по данным трекера (0 — трекер не сообщил).
    pub swarm_leechers: u32,
    pub down_rate: f64,
    pub up_rate: f64,
    /// Действующий лимит скачивания, КиБ/с (0 — без ограничения).
    pub down_limit_kib: u32,
    /// Действующий лимит отдачи, КиБ/с (0 — без ограничения).
    pub up_limit_kib: u32,
    pub eta_seconds: Option<u64>,
    /// Соотношение отдано/скачано (0.0, если скачано ещё ничего).
    /// Коэффициент раздачи: None — бесконечность (данные уже были на диске,
    /// скачано этим клиентом ноль байт).
    pub seed_ratio: Option<f64>,
    /// Сработал лимит раздачи: торрент ждёт ручного возобновления.
    pub seed_limit_reached: bool,
    /// Последовательная загрузка включена для этого торрента.
    pub sequential: bool,
    pub save_path: String,
    /// Раскладка файлов, выбранная при добавлении (1.10).
    pub content_layout: ContentLayout,
    pub added_at: i64,
    pub files: Vec<FileView>,
    pub trackers: Vec<String>,
    /// Статусы трекеров в том же порядке, что и `trackers`.
    pub tracker_status: Vec<TrackerStatus>,
    pub peers: Vec<PeerView>,
}

/// Данные быстрого возобновления: какие куски уже проверены на диске.
///
/// Нужны, чтобы после перезапуска не проверять весь торрент хэшами и не качать
/// его заново. Решение «доверять этим данным или перепроверить» принимает
/// вызывающая сторона (Tauri-слой): движок не знает ни про `session.json`, ни
/// про mtime файлов, поэтому сам он только применяет карту кусков.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeData {
    /// Число кусков — защита от применения данных чужого торрента.
    pub piece_count: u32,
    /// Размер куска из метаданных.
    pub piece_length: u32,
    /// Битовая карта проверенных кусков: старший бит — кусок 0.
    pub pieces: Vec<u8>,
}

/// Суммарные показатели по всем торрентам.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GlobalTotals {
    pub torrents: u32,
    pub active: u32,
    pub down_rate: f64,
    pub up_rate: f64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
}

/// Сводка состояния движка для окна диагностики.
///
/// Все значения — снимок «сейчас»: лимиты уже с учётом расписания, счётчики
/// берутся из тикера статистики, DHT и проброс портов — из текущего состояния.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Diagnostics {
    /// Порт входящих подключений (0 — не слушаем).
    pub listen_port: u16,
    /// DHT включён в настройках.
    pub dht: bool,
    /// Настроенный UDP-порт DHT (0 — автоматически).
    pub dht_port: u16,
    /// Сколько узлов сейчас в таблице DHT.
    pub dht_nodes: usize,
    /// Обмен пирами через PEX включён.
    pub pex: bool,
    /// Загрузка с HTTP-источников (web seeds) включена.
    pub web_seeds: bool,
    /// Прокси из настроек (`None` — напрямую).
    pub proxy: Option<String>,
    /// Проброс портов включён в настройках.
    pub port_mapping: bool,
    /// Внешний адрес проброшенного порта, `"1.2.3.4:5678"` (если проброс удался).
    pub mapped_external: Option<String>,
    /// Расписание ограничений включено.
    pub schedule_enabled: bool,
    /// Начало окна расписания, минуты от полуночи.
    pub schedule_from_min: u32,
    /// Конец окна расписания, минуты от полуночи.
    pub schedule_to_min: u32,
    /// Окно расписания активно прямо сейчас.
    pub schedule_active: bool,
    /// Действующий лимит загрузки, КиБ/с (0 — без ограничения).
    pub download_limit_kib: u32,
    /// Действующий лимит отдачи, КиБ/с (0 — без ограничения).
    pub upload_limit_kib: u32,
    /// Новые торренты качаются последовательно.
    pub sequential: bool,
    /// Всего торрентов в списке.
    pub torrents: usize,
    /// Торрентов в активной работе (загрузка, раздача, метаданные).
    pub active: usize,
    /// Подключённых пиров по всем торрентам.
    pub peers: usize,
    /// Установленных соединений по глобальному счётчику.
    pub connections: usize,
    /// Исходящих попыток подключения в процессе.
    pub connecting: usize,
    /// Глобальный лимит соединений из настроек.
    pub global_max_connections: usize,
    /// Настроенный глобальный темп новых подключений, попыток/с.
    pub connection_speed: usize,
    /// Фактических попыток за последнюю секунду.
    pub dial_attempts_per_sec: usize,
    /// Всего исходящих попыток с момента запуска.
    pub dial_attempts_total: u64,
    /// Суммарная длина очередей кандидатов на подключение.
    pub pending_candidates: usize,
    /// Суммарная скорость загрузки, байт/с.
    pub download_bps: u64,
    /// Суммарная скорость отдачи, байт/с.
    pub upload_bps: u64,
    /// Сколько секунд живёт менеджер с момента создания.
    pub uptime_secs: u64,
}

/// Источник добавления торрента.
#[derive(Debug, Clone)]
pub enum AddSource {
    /// Содержимое `.torrent`-файла.
    File(Vec<u8>),
    /// Magnet-ссылка.
    Magnet(String),
}

/// Дополнительные параметры добавления торрента.
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    /// Куда сохранять файлы (по умолчанию — `download_dir` из конфигурации).
    pub save_path: Option<PathBuf>,
    /// Индексы выбранных файлов; `None` — все файлы.
    pub files: Option<Vec<usize>>,
    /// Раскладка файлов; `None` — значение из [`EngineConfig`].
    pub content_layout: Option<ContentLayout>,
}

/// Файл в предварительном просмотре торрента.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewFile {
    pub index: usize,
    pub path: String,
    pub length: u64,
}

/// Метаданные торрента до его добавления в список.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentPreview {
    pub name: String,
    pub info_hash: String,
    pub total_bytes: u64,
    pub piece_length: u32,
    pub piece_count: u32,
    pub files: Vec<PreviewFile>,
    pub trackers: Vec<String>,
}

impl TorrentPreview {
    /// Собирает превью из разобранных метаданных.
    pub(crate) fn from_metainfo(meta: &Metainfo) -> TorrentPreview {
        TorrentPreview {
            name: meta.info.name.clone(),
            info_hash: meta.info_hash.to_hex(),
            total_bytes: meta.info.total_length,
            piece_length: meta.info.piece_length,
            piece_count: meta.info.piece_count() as u32,
            files: meta
                .info
                .files
                .iter()
                .enumerate()
                .map(|(index, file)| PreviewFile {
                    index,
                    path: file.path.clone(),
                    length: file.length,
                })
                .collect(),
            trackers: meta.trackers(),
        }
    }
}

/// Ошибки движка (сообщения уже на русском — их можно показывать в UI).
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("некорректный .torrent: {0}")]
    Metainfo(String),
    #[error("некорректная magnet-ссылка: {0}")]
    Magnet(String),
    #[error("ошибка ввода-вывода: {0}")]
    Io(String),
    #[error("торрент {0} не найден")]
    NotFound(u64),
    #[error("торрент уже добавлен: {0}")]
    Duplicate(String),
    #[error("не выбран ни один файл")]
    Selection,
    #[error("торрент ещё не готов к перепроверке")]
    NotReady,
    /// Пользователь передал значение, которое нельзя принять (список трекеров).
    #[error("{0}")]
    InvalidInput(String),
}

/// События движка (транслируются подписчикам).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EngineEvent {
    Added { id: u64, name: String },
    StateChanged { id: u64, state: TorrentState },
    Completed { id: u64, name: String },
    Error { id: u64, message: String },
    Removed { id: u64 },
}

// ---------------------------------------------------------------------------
// Флаги рантайма
// ---------------------------------------------------------------------------

/// Разделяемые флаги торрента: пауза, проверка и удаление.
#[derive(Debug, Default)]
pub(crate) struct Flags {
    /// Работа остановлена: пауза пользователя или очередь планировщика.
    paused: AtomicBool,
    /// Остановлено настройкой «не раздавать после завершения» (состояние
    /// остаётся `Completed`, а не `Paused`).
    seed_off: AtomicBool,
    /// Пользователь нажал «пауза»; такая пауза важнее лимитов очереди.
    user_paused: AtomicBool,
    /// Идёт перепроверка кусков на диске.
    checking: AtomicBool,
    removed: AtomicBool,
}

impl Flags {
    pub(crate) fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Раздача остановлена настройкой «не раздавать после завершения»:
    /// обмен стоит, но состояние остаётся «завершён».
    pub(crate) fn seed_off(&self) -> bool {
        self.seed_off.load(Ordering::Relaxed)
    }

    pub(crate) fn set_seed_off(&self, value: bool) {
        self.seed_off.store(value, Ordering::Relaxed);
    }

    pub(crate) fn user_paused(&self) -> bool {
        self.user_paused.load(Ordering::Relaxed)
    }

    pub(crate) fn set_user_paused(&self, paused: bool) {
        self.user_paused.store(paused, Ordering::Relaxed);
    }

    pub(crate) fn checking(&self) -> bool {
        self.checking.load(Ordering::Relaxed)
    }

    pub(crate) fn set_checking(&self, checking: bool) {
        self.checking.store(checking, Ordering::Relaxed);
    }

    pub(crate) fn removed(&self) -> bool {
        self.removed.load(Ordering::Relaxed)
    }

    pub(crate) fn set_removed(&self) {
        self.removed.store(true, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Лимиты раздачи
// ---------------------------------------------------------------------------

/// Учёт ограничений раздачи: сколько торрент уже раздаёт и не сработал ли лимит.
///
/// Лимиты (`seed_ratio_limit`, `seed_time_limit_min`) действуют только на раздачу:
/// после их срабатывания торрент останавливается и ждёт, пока пользователь не
/// снимет его с паузы вручную — тогда учёт начинается заново.
#[derive(Debug, Default)]
pub(crate) struct SeedMeter {
    /// Момент начала текущего непрерывного отрезка раздачи; `None` — не раздаём.
    since: Mutex<Option<Instant>>,
    /// Лимит уже сработал (флаг снимается только ручным возобновлением).
    limit_reached: AtomicBool,
}

impl SeedMeter {
    /// Отмечает, что торрент раздаёт: время копится с первого такого вызова.
    pub(crate) fn note_seeding(&self) {
        let mut since = lk(&self.since);
        if since.is_none() {
            *since = Some(Instant::now());
        }
    }

    /// Торрент больше не раздаёт — время останавливается.
    pub(crate) fn note_stopped(&self) {
        *lk(&self.since) = None;
    }

    /// Сколько торрент раздаёт в текущем отрезке.
    pub(crate) fn elapsed(&self) -> Duration {
        match *lk(&self.since) {
            Some(since) => since.elapsed(),
            None => Duration::ZERO,
        }
    }

    /// Сработал ли лимит раздачи.
    pub(crate) fn limit_reached(&self) -> bool {
        self.limit_reached.load(Ordering::Relaxed)
    }

    /// Запоминает, что лимит сработал.
    pub(crate) fn mark_limit_reached(&self) {
        self.limit_reached.store(true, Ordering::Relaxed);
    }

    /// Сбрасывает учёт: ручное возобновление начинает раздачу с чистого листа.
    pub(crate) fn reset(&self) {
        self.limit_reached.store(false, Ordering::Relaxed);
        *lk(&self.since) = None;
    }
}

/// Соотношение отдано/скачано.
///
/// Если данные уже лежали на диске (проверка нашла готовый торрент),
/// скачано этим клиентом ноль байт, но отдача идёт: коэффициент тогда
/// бесконечен, а не нулевой. Ноль означал бы «ничего не отдано» и никогда
/// не достигал лимита раздачи.
fn seed_ratio(uploaded: u64, downloaded: u64) -> f64 {
    if downloaded == 0 {
        if uploaded == 0 {
            0.0
        } else {
            f64::INFINITY
        }
    } else {
        uploaded as f64 / downloaded as f64
    }
}

/// Проверяет, не пора ли остановить раздачу по лимитам соотношения и времени.
///
/// `limit_ratio` и `limit_minutes` в нуле означают «без ограничения».
fn seed_limit_hit(limit_ratio: f64, limit_minutes: u32, ratio: f64, seeding: Duration) -> bool {
    let ratio_hit = limit_ratio > 0.0 && ratio >= limit_ratio;
    let minutes = limit_minutes as u64;
    let time_hit = minutes > 0 && seeding >= Duration::from_secs(minutes * 60);
    ratio_hit || time_hit
}

// ---------------------------------------------------------------------------
// Статистика торрента
// ---------------------------------------------------------------------------

/// Атомарная статистика одного торрента.
pub(crate) struct Stats {
    pub(crate) name: RwLock<String>,
    pub(crate) error: RwLock<Option<String>>,
    /// Текущая ошибка в состоянии `Error` вызвана недоступностью всех трекеров
    /// (тогда успешный announce вправе её снять). Ошибки диска/метаданных не
    /// трогаем.
    pub(crate) tracker_error: AtomicBool,
    pub(crate) state: Mutex<TorrentState>,
    pub(crate) total_bytes: AtomicU64,
    /// Сколько байт занимают выбранные файлы.
    pub(crate) wanted_bytes: AtomicU64,
    pub(crate) have_bytes: AtomicU64,
    pub(crate) downloaded: AtomicU64,
    pub(crate) uploaded: AtomicU64,
    pub(crate) down_rate: AtomicU64,
    pub(crate) up_rate: AtomicU64,
    /// Сколько байт реально пришло из сети.
    ///
    /// Скорость считаем по этому счётчику, а не по `downloaded` (проверенным
    /// кускам): кусок — это несколько мегабайт, и между двумя завершениями
    /// график показывал бы ноль, хотя данные шли всё время.
    pub(crate) wire_down: AtomicU64,
    pub(crate) pieces_have: AtomicU32,
    pub(crate) piece_count: AtomicU32,
    pub(crate) piece_length: AtomicU32,
    pub(crate) peers_connected: AtomicU32,
    pub(crate) peers_known: AtomicU32,
    /// Размер роя по последнему ответу трекера (0 — трекер не сообщил).
    pub(crate) swarm_seeds: AtomicU32,
    pub(crate) swarm_leechers: AtomicU32,
    pub(crate) files: RwLock<Vec<FileView>>,
    pub(crate) trackers: RwLock<Vec<String>>,
    /// Здоровье каждого трекера по URL; чистится при смене списка.
    pub(crate) tracker_health: RwLock<BTreeMap<String, TrackerStatus>>,
    pub(crate) peers: RwLock<Vec<PeerView>>,
    last_down: AtomicU64,
    last_up: AtomicU64,
    last_sample: Mutex<Instant>,
    /// Короткое окно скорости — то, что видно в колонке «скорость».
    down_window: Mutex<RateWindow>,
    up_window: Mutex<RateWindow>,
    /// Длинное окно скорости — только для оценки остатка.
    down_long: Mutex<RateWindow>,
    /// Сглаженная оценка остатка и момент её последнего пересчёта.
    eta: Mutex<EtaState>,
}

/// Кольцевое окно отсчётов скорости: сумма байт и сумма времени.
///
/// Храним именно пары «байты / секунды», а не готовую скорость: среднее по
/// окну равно `сумма байт / сумма времени`, поэтому неровные интервалы между
/// тиками не искажают результат.
struct RateWindow {
    samples: std::collections::VecDeque<(f64, u64)>,
    cap: usize,
    bytes: u64,
    seconds: f64,
}

impl RateWindow {
    fn new(cap: usize) -> RateWindow {
        RateWindow {
            samples: std::collections::VecDeque::with_capacity(cap),
            cap: cap.max(1),
            bytes: 0,
            seconds: 0.0,
        }
    }

    /// Добавляет отсчёт, вытесняя самый старый за пределами окна.
    fn push(&mut self, dt: f64, bytes: u64) {
        self.samples.push_back((dt, bytes));
        self.bytes = self.bytes.saturating_add(bytes);
        self.seconds += dt;
        while self.samples.len() > self.cap {
            if let Some((old_dt, old_bytes)) = self.samples.pop_front() {
                self.bytes = self.bytes.saturating_sub(old_bytes);
                self.seconds = (self.seconds - old_dt).max(0.0);
            }
        }
    }

    /// Средняя скорость по окну, байт/с.
    fn rate(&self) -> f64 {
        if self.seconds <= 0.0 {
            0.0
        } else {
            self.bytes as f64 / self.seconds
        }
    }

    /// Наполнилось ли окно хотя бы наполовину — до этого оценка слишком шумная.
    fn filled(&self) -> bool {
        self.samples.len() * 2 >= self.cap
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.bytes = 0;
        self.seconds = 0.0;
    }
}

/// Состояние сглаженной оценки остатка.
#[derive(Default)]
struct EtaState {
    value: Option<u64>,
    updated: Option<Instant>,
}

impl Stats {
    pub(crate) fn new(name: String, state: TorrentState) -> Stats {
        Stats {
            name: RwLock::new(name),
            error: RwLock::new(None),
            tracker_error: AtomicBool::new(false),
            state: Mutex::new(state),
            total_bytes: AtomicU64::new(0),
            wanted_bytes: AtomicU64::new(0),
            have_bytes: AtomicU64::new(0),
            downloaded: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            down_rate: AtomicU64::new(0f64.to_bits()),
            up_rate: AtomicU64::new(0f64.to_bits()),
            wire_down: AtomicU64::new(0),
            pieces_have: AtomicU32::new(0),
            piece_count: AtomicU32::new(0),
            piece_length: AtomicU32::new(0),
            peers_connected: AtomicU32::new(0),
            peers_known: AtomicU32::new(0),
            swarm_seeds: AtomicU32::new(0),
            swarm_leechers: AtomicU32::new(0),
            files: RwLock::new(Vec::new()),
            trackers: RwLock::new(Vec::new()),
            tracker_health: RwLock::new(BTreeMap::new()),
            peers: RwLock::new(Vec::new()),
            last_down: AtomicU64::new(0),
            last_up: AtomicU64::new(0),
            last_sample: Mutex::new(Instant::now()),
            down_window: Mutex::new(RateWindow::new(RATE_WINDOW)),
            up_window: Mutex::new(RateWindow::new(RATE_WINDOW)),
            down_long: Mutex::new(RateWindow::new(ETA_WINDOW)),
            eta: Mutex::new(EtaState::default()),
        }
    }

    /// Заполняет метаданные после разбора `.torrent`.
    pub(crate) fn set_meta(&self, meta: &Metainfo, paths: &[String]) {
        *wr(&self.name) = meta.info.name.clone();
        self.total_bytes
            .store(meta.info.total_length, Ordering::Relaxed);
        self.wanted_bytes
            .store(meta.info.total_length, Ordering::Relaxed);
        self.piece_count
            .store(meta.info.piece_count() as u32, Ordering::Relaxed);
        self.piece_length
            .store(meta.info.piece_length, Ordering::Relaxed);
        *wr(&self.files) = meta
            .info
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| FileView {
                // Путь берётся из раскладки (1.10): движок может добавить
                // корневую папку раздачи или, наоборот, убрать её.
                path: paths
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| file.path.clone()),
                length: file.length,
                downloaded: 0,
                selected: true,
                priority: FilePriority::Normal,
            })
            .collect();
    }

    /// Заменяет список трекеров, сохраняя статусы для оставшихся адресов.
    pub(crate) fn set_trackers(&self, trackers: Vec<String>) {
        let mut health = wr(&self.tracker_health);
        health.retain(|url, _| trackers.contains(url));
        for url in &trackers {
            health.entry(url.clone()).or_insert_with(|| TrackerStatus {
                url: url.clone(),
                state: TrackerHealthState::Unknown,
                message: None,
                peers: 0,
                consecutive_failures: 0,
            });
        }
        *wr(&self.trackers) = trackers;
    }

    /// Статусы трекеров в порядке списка торрента.
    pub(crate) fn tracker_statuses(&self) -> Vec<TrackerStatus> {
        let urls = rd(&self.trackers).clone();
        let health = rd(&self.tracker_health);
        urls.into_iter()
            .map(|url| {
                health.get(&url).cloned().unwrap_or(TrackerStatus {
                    url,
                    state: TrackerHealthState::Unknown,
                    message: None,
                    peers: 0,
                    consecutive_failures: 0,
                })
            })
            .collect()
    }

    /// Отмечает успешное объявление трекера.
    pub(crate) fn tracker_succeeded(&self, url: &str, peers: usize) {
        let mut health = wr(&self.tracker_health);
        let entry = health
            .entry(url.to_string())
            .or_insert_with(|| TrackerStatus {
                url: url.to_string(),
                state: TrackerHealthState::Unknown,
                message: None,
                peers: 0,
                consecutive_failures: 0,
            });
        entry.state = TrackerHealthState::Ok;
        entry.message = None;
        entry.peers = peers.min(u32::MAX as usize) as u32;
        entry.consecutive_failures = 0;
    }

    /// Отмечает неудачное объявление и возвращает длину серии неудач.
    pub(crate) fn tracker_failed(&self, url: &str, message: &str) -> u32 {
        let mut health = wr(&self.tracker_health);
        let entry = health
            .entry(url.to_string())
            .or_insert_with(|| TrackerStatus {
                url: url.to_string(),
                state: TrackerHealthState::Unknown,
                message: None,
                peers: 0,
                consecutive_failures: 0,
            });
        entry.state = TrackerHealthState::Error;
        entry.message = Some(message.to_string());
        entry.peers = 0;
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.consecutive_failures
    }

    /// Обновляет отметки выбранных файлов, приоритеты и объём нужных данных.
    pub(crate) fn set_selection(&self, selection: &Selection) {
        self.wanted_bytes
            .store(selection.bytes(), Ordering::Relaxed);
        let flags = selection.files();
        let priorities = selection.priorities();
        for (index, file) in wr(&self.files).iter_mut().enumerate() {
            if let Some(selected) = flags.get(index) {
                file.selected = *selected;
            }
            if let Some(priority) = priorities.get(index) {
                file.priority = *priority;
                // Приоритет — источник истины для выбора файла.
                file.selected = *priority != FilePriority::Skip;
            }
        }
    }

    /// Пересчитывает скорости (вызывается тикером раз в 500 мс).
    pub(crate) fn tick(&self) {
        let (delta_down, delta_up, elapsed) = {
            let mut last = lk(&self.last_sample);
            let elapsed = last.elapsed().as_secs_f64();
            *last = Instant::now();
            let down = self.wire_down.load(Ordering::Relaxed);
            let up = self.uploaded.load(Ordering::Relaxed);
            (
                down.saturating_sub(self.last_down.swap(down, Ordering::Relaxed)),
                up.saturating_sub(self.last_up.swap(up, Ordering::Relaxed)),
                elapsed,
            )
        };
        // Пауза процесса (сон машины, отладчик, заморозка окна) даёт один
        // огромный интервал: если добавить его в окно, средняя скорость
        // просядет почти до нуля на все следующие 8 секунд. Такие отсчёты
        // просто выбрасываем и начинаем окно заново.
        let stale = elapsed > STALE_SAMPLE;
        let dt = if stale { 0.0 } else { elapsed.max(0.05) };
        push_rate(&self.down_window, &self.down_rate, dt, delta_down, stale);
        push_rate(&self.up_window, &self.up_rate, dt, delta_up, stale);
        // Длинное окно наполняем всегда, чтобы ETA не «забывала» историю
        // из-за одного пропущенного тика.
        let mut long = lk(&self.down_long);
        if stale {
            long.clear();
        } else {
            long.push(dt, delta_down);
        }
    }

    /// Сбрасывает базовую линию скорости на восстановленные счётчики (D25).
    ///
    /// Без этого первый тик после перезапуска видит «uploaded — 0» и
    /// показывает десятки гигабайт в секунду.
    pub(crate) fn reset_rate_baseline(&self, uploaded: u64) {
        self.last_up.store(uploaded, Ordering::Relaxed);
        self.last_down
            .store(self.wire_down.load(Ordering::Relaxed), Ordering::Relaxed);
        lk(&self.down_window).clear();
        lk(&self.up_window).clear();
        lk(&self.down_long).clear();
        self.down_rate.store(0f64.to_bits(), Ordering::Relaxed);
        self.up_rate.store(0f64.to_bits(), Ordering::Relaxed);
    }

    /// Скорость для оценки остатка, байт/с.
    ///
    /// Берём длинное окно, но пока оно не наполнилось наполовину (первые
    /// ~15 секунд жизни торрента) — короткое, иначе ETA в начале загрузки
    /// считается по одному-двум отсчётам.
    fn eta_rate(&self) -> f64 {
        let long = lk(&self.down_long);
        if long.filled() && long.rate() > 0.0 {
            long.rate()
        } else {
            drop(long);
            load_f64(&self.down_rate)
        }
    }

    /// Оценка времени до завершения, секунды.
    ///
    /// Раньше ETA считалась как `остаток / мгновенная скорость` на каждый
    /// кадр: скорость дрожала на ±30 %, и оценка перескакивала с «40 минут»
    /// на «3 часа» между соседними отрисовками. Теперь скорость берётся за
    /// 30 секунд, сама оценка смешивается с предыдущей (70/30) и
    /// пересчитывается не чаще раза в секунду — цифра ползёт плавно и при
    /// этом честно догоняет реальность за несколько секунд.
    fn eta_estimate(&self, remaining: u64) -> Option<u64> {
        let mut eta = lk(&self.eta);
        let now = Instant::now();
        if remaining == 0 {
            // Докачивать нечего — оценки нет (контракт снимка: `None`, а не
            // «ноль секунд»). Заодно сбрасываем накопленное значение, иначе
            // после возобновления загрузки первая цифра была бы старой.
            eta.value = None;
            eta.updated = None;
            return None;
        }
        if let Some(updated) = eta.updated {
            if now.duration_since(updated) < ETA_REFRESH {
                return eta.value;
            }
        }
        let rate = self.eta_rate();
        let next = if rate >= ETA_MIN_RATE {
            let raw = remaining as f64 / rate;
            match eta.value {
                Some(previous) => Some((previous as f64 * 0.7 + raw * 0.3).round() as u64),
                None => Some(raw.round() as u64),
            }
        } else {
            // Скорости нет — прогнозировать нечего, честнее показать прочерк.
            None
        };
        eta.value = next;
        eta.updated = Some(now);
        next
    }
}

/// Кладёт отсчёт в окно и обновляет показываемую скорость.
fn push_rate(window: &Mutex<RateWindow>, shown: &AtomicU64, dt: f64, bytes: u64, stale: bool) {
    let mut window = lk(window);
    if stale {
        window.clear();
        store_f64(shown, 0.0);
        return;
    }
    window.push(dt, bytes);
    // Порог в 1 байт/с убирает «0,3 Б/с» на простаивающем торренте: окно
    // из нулевых отсчётов само даёт ровно 0, поэтому принудительных
    // сбросов вроде прежнего `next < 1.0` больше не нужно.
    store_f64(shown, window.rate());
}

// ---------------------------------------------------------------------------
// Торрент-хэндл
// ---------------------------------------------------------------------------

/// Локальные лимиты скорости одного торрента, КиБ/с (0 — без ограничения).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Limits {
    pub(crate) down_kib: u32,
    pub(crate) up_kib: u32,
}

/// Вид торрента для планировщика очереди.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanKind {
    /// Недокачанный торрент (включая ожидание метаданных magnet).
    Download,
    /// Всё нужное уже на диске, торрент раздаёт.
    Seed,
    /// В очередь не встаёт: пауза пользователя, проверка, ошибка.
    Idle,
}

/// Строка планировщика: торрент и его вид.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlanEntry {
    pub(crate) id: u64,
    pub(crate) kind: PlanKind,
    pub(crate) user_paused: bool,
}

/// Выбирает торренты, которые должны быть активны при заданных лимитах.
///
/// `entries` идут в порядке очереди (сначала добавленные). `limits` —
/// (сколько качать, сколько раздавать); 0 означает «без ограничения».
/// Пауза пользователя важнее лимитов и не занимает слот, поэтому такие
/// торренты в результат не попадают.
pub(crate) fn plan(entries: &[PlanEntry], limits: (usize, usize)) -> Vec<u64> {
    let (max_downloads, max_seeds) = limits;
    let mut downloads = 0usize;
    let mut seeds = 0usize;
    let mut active = Vec::new();
    for entry in entries {
        if entry.user_paused {
            continue;
        }
        match entry.kind {
            PlanKind::Idle => {}
            PlanKind::Download => {
                if max_downloads == 0 || downloads < max_downloads {
                    downloads += 1;
                    active.push(entry.id);
                }
            }
            PlanKind::Seed => {
                if max_seeds == 0 || seeds < max_seeds {
                    seeds += 1;
                    active.push(entry.id);
                }
            }
        }
    }
    active
}

/// Приводит набор активных торрентов в соответствие с лимитами очереди.
///
/// Каркас планировщика: лишние торренты паркуются (состояние `Queued`), а
/// освободившиеся слоты достаются тем, кого добавили раньше. Вызывается после
/// любого изменения, влияющего на очередь, и каждый тик статистики — поэтому
/// ограничения работают, даже если состояние изменилось само (например,
/// торрент докачался и хочет стать раздачей).
fn schedule(inner: &Arc<Inner>) {
    let limits = {
        let config = rd(&inner.config);
        (config.max_active_downloads, config.max_active_seeds)
    };
    let mut handles: Vec<Arc<TorrentHandle>> = rd(&inner.handles).clone();
    // Очередь — в порядке добавления: `added_at`, затем id.
    handles.sort_by_key(|handle| (handle.added_at, handle.id));
    let kinds: Vec<PlanKind> = handles.iter().map(|handle| handle.plan_kind()).collect();
    let entries: Vec<PlanEntry> = handles
        .iter()
        .zip(kinds.iter())
        .map(|(handle, kind)| PlanEntry {
            id: handle.id,
            kind: *kind,
            user_paused: handle.flags.user_paused(),
        })
        .collect();
    let active: std::collections::HashSet<u64> = plan(&entries, limits).into_iter().collect();
    for (handle, kind) in handles.iter().zip(kinds.iter()) {
        // `Idle` — проверка, ошибка, пауза пользователя, выключенная раздача
        // или сработавший лимит раздачи: слот такому торренту не нужен.
        if *kind == PlanKind::Idle {
            // Но «не нужен слот» не значит «можно продолжать обмен»: при
            // выключенной раздаче или лимите торрент обязан встать, иначе
            // session_loop продолжает отдавать блоки, а трекер и кондуктор
            // работают, хотя интерфейс показывает паузу.
            handle.stop_for_idle();
            continue;
        }
        if active.contains(&handle.id) {
            handle.activate(*kind);
        } else {
            handle.park();
        }
    }
}

/// Применяет готовый выбор файлов к снимку и рантайму торрента.
///
/// Общий путь для [`TorrentManager::set_file_selection`] и
/// [`TorrentManager::set_file_priorities`]: оба меняют только набор нужных
/// кусков и их приоритеты.
fn apply_selection(handle: &Arc<TorrentHandle>, selection: Selection) {
    *wr(&handle.selection) = selection.clone();
    handle.stats.set_selection(&selection);
    if let Some(runtime) = handle.runtime_clone() {
        runtime.apply_selection(&selection);
    }
}

/// Синхронная часть торрента: живёт с момента добавления до удаления,
/// даже пока метаданные magnet-ссылки ещё не получены.
pub(crate) struct TorrentHandle {
    pub(crate) id: u64,
    pub(crate) info_hash: InfoHash,
    pub(crate) magnet: Option<Magnet>,
    pub(crate) stats: Arc<Stats>,
    pub(crate) flags: Arc<Flags>,
    pub(crate) env: Env,
    pub(crate) added_at: i64,
    pub(crate) save_dir: PathBuf,
    /// Раскладка файлов, выбранная при добавлении (1.10).
    pub(crate) content_layout: ContentLayout,
    pub(crate) meta: RwLock<Option<Metainfo>>,
    pub(crate) runtime: Mutex<Option<Arc<torrent::Runtime>>>,
    /// Текущий выбор файлов (нужные куски).
    pub(crate) selection: RwLock<Selection>,
    /// Локальные лимиты скорости.
    pub(crate) limits: Arc<RwLock<Limits>>,
    /// Выбор, заданный при добавлении magnet: применится после метаданных.
    pub(crate) pending_files: Mutex<Option<Vec<usize>>>,
    /// Приоритеты, заданные до получения метаданных (важнее `pending_files`).
    pub(crate) pending_priorities: Mutex<Option<Vec<FilePriority>>>,
    /// Учёт лимитов раздачи по соотношению и времени.
    pub(crate) seed_meter: SeedMeter,
    /// Последовательная загрузка кусков: переживает отсутствие рантайма
    /// (magnet без метаданных) и применяется при его создании.
    pub(crate) sequential: AtomicBool,
}

impl TorrentHandle {
    pub(crate) fn runtime_clone(&self) -> Option<Arc<torrent::Runtime>> {
        lk(&self.runtime).clone()
    }

    /// Карта проверенных кусков: `None`, пока нет метаданных или рантайма.
    pub(crate) fn resume_data(&self) -> Option<ResumeData> {
        let meta = rd(&self.meta).clone()?;
        let runtime = self.runtime_clone()?;
        Some(ResumeData {
            piece_count: meta.info.piece_count() as u32,
            piece_length: meta.info.piece_length,
            pieces: runtime.have_bitfield().as_bytes().to_vec(),
        })
    }

    /// Применяет карту кусков из сессии, не читая диск.
    ///
    /// Ошибка вместо паники: карта могла быть сохранена другой версией торрента
    /// (другие куски) или испортиться при записи файла сессии.
    pub(crate) fn apply_resume(&self, data: &ResumeData) -> Result<(), String> {
        let meta = rd(&self.meta)
            .clone()
            .ok_or_else(|| "метаданные ещё не получены".to_string())?;
        let piece_count = meta.info.piece_count();
        if data.piece_count as usize != piece_count {
            return Err(format!(
                "карта возобновления от другого торрента: {} кусков вместо {piece_count}",
                data.piece_count
            ));
        }
        if data.piece_length != meta.info.piece_length {
            return Err(format!(
                "карта возобновления не подходит: кусок {} байт вместо {}",
                data.piece_length, meta.info.piece_length
            ));
        }
        let expected = piece_count.div_ceil(8);
        if data.pieces.len() != expected {
            return Err(format!(
                "карта возобновления повреждена: {} байт вместо {expected}",
                data.pieces.len()
            ));
        }
        let Some(runtime) = self.runtime_clone() else {
            return Err("торрент ещё не запускался: применять карту некуда".to_string());
        };
        let have = crate::bitfield::Bitfield::from_bytes(data.pieces.clone(), piece_count);
        runtime.apply_have(&have, &meta)
    }

    pub(crate) fn effective_state(&self) -> TorrentState {
        // Проверка хэшей важнее паузы: пользователь должен видеть прогресс.
        if self.flags.checking() {
            return TorrentState::Checking;
        }
        let state = *lk(&self.stats.state);
        if !self.flags.paused() {
            // Ошибка (трекер отверг, диск) важнее рабочего состояния, но
            // пользовательская пауза важнее ошибки: на паузе состояние
            // остаётся «пауза», а текст ошибки виден в снимке.
            if rd(&self.stats.error).is_some() {
                return TorrentState::Error;
            }
            return state;
        }
        // Очередь планировщика, пауза пользователя и «не раздавать после
        // завершения» выглядят по-разному.
        if state == TorrentState::Queued {
            TorrentState::Queued
        } else if self.flags.seed_off() {
            // Раздача выключена настройкой: обмен стоит, торрент завершён.
            TorrentState::Completed
        } else {
            TorrentState::Paused
        }
    }

    /// Вид торрента для планировщика очереди.
    pub(crate) fn plan_kind(&self) -> PlanKind {
        if self.flags.removed() || self.flags.checking() || self.flags.user_paused() {
            return PlanKind::Idle;
        }
        if *lk(&self.stats.state) == TorrentState::Error {
            return PlanKind::Idle;
        }
        match self.runtime_clone() {
            Some(runtime) => {
                if !runtime.is_complete() {
                    PlanKind::Download
                } else if !rd(&self.env.config).seed_after_complete {
                    // Раздача выключена: слот не нужен.
                    PlanKind::Idle
                } else if self.seed_meter.limit_reached() {
                    // Лимит раздачи сработал: торрент ждёт ручного возобновления.
                    PlanKind::Idle
                } else {
                    PlanKind::Seed
                }
            }
            // Метаданные ещё не получены — это тоже активная загрузка.
            None if self.magnet.is_some() => PlanKind::Download,
            None => PlanKind::Idle,
        }
    }

    /// Возвращает торрент в работу: планировщик выдал ему слот.
    fn activate(self: &Arc<Self>, kind: PlanKind) {
        // Пока планировщик шёл к торренту, трекер мог сообщить об ошибке.
        // Состояние ошибки важнее решения очереди: иначе она затрётся
        // «скачивается» и торрент будет выглядеть живым.
        if *lk(&self.stats.state) == TorrentState::Error {
            return;
        }
        let target = match kind {
            PlanKind::Download if self.runtime_clone().is_some() => TorrentState::Downloading,
            PlanKind::Download => TorrentState::Metadata,
            PlanKind::Seed => TorrentState::Seeding,
            PlanKind::Idle => return,
        };
        let was_paused = self.flags.paused();
        self.flags.set_paused(false);
        self.flags.set_seed_off(false);
        if *lk(&self.stats.state) != target {
            self.set_state(target);
        }
        if !was_paused {
            return;
        }
        match self.runtime_clone() {
            Some(runtime) => {
                // Файлы могли быть закрыты на запись во время паузы или
                // проверки — перед обменом снова открываем их на запись.
                if kind == PlanKind::Download {
                    if let Err(message) = runtime.acquire_writes() {
                        self.fail(message);
                        return;
                    }
                }
                runtime.requeue_peers();
            }
            None => {
                if self.magnet.is_some() {
                    torrent::start_metadata_fetch(self);
                }
            }
        }
    }

    /// Останавливает обмен у готового торрента, которому не нужен слот:
    /// раздача выключена в настройках или сработал лимит ratio/времени.
    ///
    /// В отличие от [`TorrentHandle::park`] состояние — `Paused`, а не
    /// `Queued`: торрент не ждёт очередь, он именно остановлен до ручного
    /// возобновления (так это и обещает CORE_API).
    fn stop_for_idle(&self) {
        if self.flags.removed() || self.flags.checking() || self.flags.user_paused() {
            return;
        }
        if *lk(&self.stats.state) == TorrentState::Error {
            return;
        }
        let Some(runtime) = self.runtime_clone() else {
            return;
        };
        // Останавливаем только завершённые раздачи: незавершённый торрент без
        // слота уже припаркован планировщиком, и трогать его не нужно.
        if !runtime.is_complete() {
            return;
        }
        let limited = self.seed_meter.limit_reached();
        // После проверки торрент может уже стоять в паузе: причину всё равно
        // надо зафиксировать, иначе «не раздавать» выглядит как пауза.
        self.flags.set_seed_off(!limited);
        self.flags.set_paused(true);
        self.release_writes();
        self.set_state(if limited {
            TorrentState::Paused
        } else {
            // «Не раздавать после завершения»: торрент завершён, обмен стоит.
            TorrentState::Completed
        });
        // Трекеру сообщаем stopped: раздача остановлена, а не упала.
        runtime.wake_announcer();
    }

    /// Ставит торрент в очередь: работа замирает, файлы закрываются на запись.
    fn park(&self) {
        if self.flags.paused() && *lk(&self.stats.state) == TorrentState::Queued {
            return;
        }
        self.flags.set_paused(true);
        self.release_writes();
        if *lk(&self.stats.state) != TorrentState::Queued {
            self.set_state(TorrentState::Queued);
        }
    }

    /// Закрывает файлы на запись, оставляя их доступными для чтения.
    ///
    /// Так Windows отпускает `.exe` и другие скачанные файлы: их можно запускать
    /// и открывать, пока торрент стоит на паузе или в очереди.
    pub(crate) fn release_writes(&self) {
        if let Some(runtime) = self.runtime_clone() {
            if let Err(message) = runtime.release_writes() {
                let _ = self.env.events.send(EngineEvent::Error {
                    id: self.id,
                    message,
                });
            }
        }
    }

    /// Пауза по требованию пользователя: в очередь за слотом такой торрент
    /// не встаёт, пока его не снимут с паузы.
    pub(crate) fn pause_for_user(&self) {
        self.flags.set_user_paused(true);
        self.flags.set_paused(true);
        self.release_writes();
        // Будим трекер: иначе event=stopped ждал бы конца интервала announce
        // (до 30 минут), и мы висели бы в списке пиров трекера.
        if let Some(runtime) = self.runtime_clone() {
            runtime.wake_announcer();
        }
        if *lk(&self.stats.state) != TorrentState::Paused {
            self.set_state(TorrentState::Paused);
        }
    }

    pub(crate) fn set_state(&self, state: TorrentState) {
        *lk(&self.stats.state) = state;
        let _ = self
            .env
            .events
            .send(EngineEvent::StateChanged { id: self.id, state });
    }

    /// Снимает состояние ошибки.
    ///
    /// Нужно ручному возобновлению: `plan_kind()` для `Error` возвращает
    /// `Idle`, `activate()` не вызывается, и кнопка «Возобновить» на упавшем
    /// торренте не делала ничего — помогало только «Пауза» + «Возобновить».
    fn revive(&self) {
        if *lk(&self.stats.state) != TorrentState::Error {
            return;
        }
        *wr(&self.stats.error) = None;
        self.stats.tracker_error.store(false, Ordering::Relaxed);
        self.set_state(TorrentState::Queued);
    }
    /// Переводит торрент в состояние ошибки и уведомляет подписчиков.
    pub(crate) fn fail(&self, message: impl Into<String>) {
        let message = message.into();
        *wr(&self.stats.error) = Some(message.clone());
        self.stats.tracker_error.store(false, Ordering::Relaxed);
        *lk(&self.stats.state) = TorrentState::Error;
        let _ = self.env.events.send(EngineEvent::StateChanged {
            id: self.id,
            state: TorrentState::Error,
        });
        let _ = self.env.events.send(EngineEvent::Error {
            id: self.id,
            message,
        });
    }

    pub(crate) fn tick(&self) {
        self.stats.tick();
        if let Some(runtime) = self.runtime_clone() {
            // Раз в 30 с сменяем «пробного» пира: без этого новые сиды вне
            // топ-8 никогда не получают от нас данные и не разчокивают нас.
            runtime.tick_optimistic();
            runtime.sync_peer_view();
        }
        self.tick_seed_limit();
    }

    /// Считает время раздачи и проверяет лимиты соотношения/времени.
    ///
    /// Вызывается тикером раз в 500 мс; сама по себе ничего не останавливает —
    /// выставленный флаг увидит [`TorrentHandle::plan_kind`] и очередь снимет
    /// торрент со слота.
    fn tick_seed_limit(&self) {
        let seeding = *lk(&self.stats.state) == TorrentState::Seeding;
        if !seeding || self.flags.paused() {
            // Вне раздачи время не копим, уже сработавший лимит не сбрасываем:
            // это делает только ручное возобновление.
            self.seed_meter.note_stopped();
            return;
        }
        self.seed_meter.note_seeding();
        if self.seed_meter.limit_reached() {
            return;
        }
        let config = rd(&self.env.config).clone();
        if config.seed_ratio_limit <= 0.0 && config.seed_time_limit_min == 0 {
            return;
        }
        let ratio = seed_ratio(
            self.stats.uploaded.load(Ordering::Relaxed),
            self.stats.downloaded.load(Ordering::Relaxed),
        );
        if seed_limit_hit(
            config.seed_ratio_limit,
            config.seed_time_limit_min,
            ratio,
            self.seed_meter.elapsed(),
        ) {
            self.seed_meter.mark_limit_reached();
        }
    }

    /// Доля скачанных байт по каждому файлу (для колонки «прогресс файла»).
    fn file_bytes(&self) -> Vec<u64> {
        let meta = rd(&self.meta).clone();
        let Some(meta) = meta else {
            return Vec::new();
        };
        let runtime = self.runtime_clone();
        let have = match runtime {
            Some(runtime) => runtime.have_bitfield(),
            None => crate::bitfield::Bitfield::new(meta.info.piece_count()),
        };
        let files = &meta.info.files;
        let mut out = vec![0u64; files.len()];
        for index in 0..meta.info.piece_count() {
            if !have.get(index) {
                continue;
            }
            let start = meta.info.piece_offset(index);
            let end = start + meta.info.piece_size(index) as u64;
            let mut pos = files.partition_point(|file| file.offset + file.length <= start);
            while pos < files.len() && files[pos].offset < end {
                let from = start.max(files[pos].offset);
                let to = end.min(files[pos].offset + files[pos].length);
                out[pos] += to.saturating_sub(from);
                pos += 1;
            }
        }
        out
    }

    pub(crate) fn snapshot(&self) -> TorrentSnapshot {
        let state = self.effective_state();
        let total = self.stats.total_bytes.load(Ordering::Relaxed);
        let wanted_bytes = self.stats.wanted_bytes.load(Ordering::Relaxed);
        let mut files = rd(&self.stats.files).clone();
        let per_file = self.file_bytes();
        if per_file.len() == files.len() {
            for (file, bytes) in files.iter_mut().zip(per_file) {
                file.downloaded = bytes;
            }
        }
        // Прогресс и ETA считаются по выбранным файлам: скачанные байты чужих
        // файлов в зачёт не идут, хотя и остаются на диске.
        let wanted_have: u64 = files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.downloaded)
            .sum();
        let down_rate = load_f64(&self.stats.down_rate);
        let up_rate = load_f64(&self.stats.up_rate);
        let remaining = wanted_bytes.saturating_sub(wanted_have);
        let eta = self.stats.eta_estimate(remaining);
        let limits = *rd(&self.limits);
        let downloaded = self.stats.downloaded.load(Ordering::Relaxed);
        let uploaded = self.stats.uploaded.load(Ordering::Relaxed);
        TorrentSnapshot {
            id: self.id,
            name: rd(&self.stats.name).clone(),
            content_layout: self.content_layout,
            info_hash: self.info_hash.to_hex(),
            state,
            error: rd(&self.stats.error).clone(),
            total_bytes: total,
            wanted_bytes,
            downloaded_bytes: downloaded,
            remaining_bytes: remaining,
            uploaded_bytes: uploaded,
            progress: if wanted_bytes == 0 {
                0.0
            } else {
                (wanted_have as f64 / wanted_bytes as f64).clamp(0.0, 1.0)
            },
            piece_count: self.stats.piece_count.load(Ordering::Relaxed),
            piece_length: self.stats.piece_length.load(Ordering::Relaxed),
            pieces_have: self.stats.pieces_have.load(Ordering::Relaxed),
            peers_connected: self.stats.peers_connected.load(Ordering::Relaxed),
            peers_known: self.stats.peers_known.load(Ordering::Relaxed),
            swarm_seeds: self.stats.swarm_seeds.load(Ordering::Relaxed),
            swarm_leechers: self.stats.swarm_leechers.load(Ordering::Relaxed),
            down_rate,
            up_rate,
            down_limit_kib: effective_limit(self.env.now.down_kib(), limits.down_kib),
            up_limit_kib: effective_limit(self.env.now.up_kib(), limits.up_kib),
            eta_seconds: eta,
            seed_ratio: if downloaded == 0 {
                if uploaded == 0 {
                    Some(0.0)
                } else {
                    None
                }
            } else {
                Some(uploaded as f64 / downloaded as f64)
            },
            seed_limit_reached: self.seed_meter.limit_reached(),
            sequential: self.sequential.load(Ordering::Relaxed),
            save_path: self.save_dir.to_string_lossy().into_owned(),
            added_at: self.added_at,
            files,
            trackers: rd(&self.stats.trackers).clone(),
            tracker_status: self.stats.tracker_statuses(),
            peers: rd(&self.stats.peers).clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Менеджер торрентов
// ---------------------------------------------------------------------------

/// Приводит список трекеров к виду, который принимает движок.
///
/// Обрезает пробелы, выбрасывает пустые строки и повторы без учёта регистра,
/// проверяет схему (`http`, `https`, `udp`) и наличие хоста. Адреса сверх
/// [`MAX_TRACKERS`] отбрасываются: движок всё равно не станет опрашивать их
/// все, а список не должен расти без предела.
fn normalize_trackers(urls: Vec<String>) -> Result<Vec<String>, EngineError> {
    let mut out: Vec<String> = Vec::new();
    for url in urls {
        let url = url.trim();
        if url.is_empty() {
            continue;
        }
        let parsed = url::Url::parse(url)
            .map_err(|_| EngineError::InvalidInput(format!("некорректный адрес трекера: {url}")))?;
        if !matches!(parsed.scheme(), "http" | "https" | "udp") {
            return Err(EngineError::InvalidInput(format!(
                "неподдерживаемая схема трекера: {url}"
            )));
        }
        if parsed.host_str().is_none() {
            return Err(EngineError::InvalidInput(format!(
                "в адресе трекера нет хоста: {url}"
            )));
        }
        if out.iter().any(|seen| seen.eq_ignore_ascii_case(url)) {
            continue;
        }
        if out.len() == MAX_TRACKERS {
            break;
        }
        out.push(url.to_string());
    }
    Ok(out)
}

/// Снимок глобального учёта соединений для диагностики.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ConnectionSnapshot {
    /// Установлено соединений с пирами по всем торрентам.
    pub peers: usize,
    /// Исходящих попыток подключения в процессе (TCP/uTP/handshake).
    pub attempts: usize,
    /// Сколько новых попыток начато за последнюю секунду.
    pub attempts_last_second: usize,
    /// Всего исходящих попыток с момента запуска.
    pub attempts_total: u64,
}

#[derive(Debug)]
struct ConnectionState {
    /// Зарегистрированные пиры (исходящие и входящие).
    peers: usize,
    /// Начатые, но ещё не завершившиеся исходящие попытки.
    attempts: usize,
    /// Токены глобального темпа подключений.
    tokens: f64,
    last: Instant,
    /// Времена попыток за последнюю секунду — для диагностики.
    recent: VecDeque<Instant>,
    attempts_total: u64,
}

/// Глобальный лимит соединений и token-bucket темпа подключений.
///
/// Один на весь менеджер: лимит действует на все торренты вместе, иначе
/// 12 торрентов по 200 пиров дают до 2400 сокетов и забивают conntrack
/// домашнего роутера. Попытка подключения резервирует слот ещё до TCP/uTP,
/// а после успешного handshake превращается в зарегистрированного пира.
pub(crate) struct SharedConnections {
    state: Mutex<ConnectionState>,
}

impl SharedConnections {
    pub(crate) fn new() -> SharedConnections {
        SharedConnections {
            // Стартуем с пустым ведром: первые подключения пойдут с темпом
            // connection_speed, а не burst-ом на сотни сокетов.
            state: Mutex::new(ConnectionState {
                peers: 0,
                attempts: 0,
                tokens: 0.0,
                last: Instant::now(),
                recent: VecDeque::new(),
                attempts_total: 0,
            }),
        }
    }

    fn prune_recent(recent: &mut VecDeque<Instant>, now: Instant) {
        while recent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > Duration::from_secs(1))
        {
            recent.pop_front();
        }
    }

    fn refill(state: &mut ConnectionState, now: Instant, speed: usize) {
        let elapsed = now.saturating_duration_since(state.last).as_secs_f64();
        if elapsed > 0.0 {
            let rate = speed.max(1) as f64;
            state.tokens = (state.tokens + elapsed * rate).min(rate);
            state.last = now;
        }
        Self::prune_recent(&mut state.recent, now);
    }

    /// Пытается начать исходящую попытку в момент `now`.
    ///
    /// Учитывает и глобальный лимит (`peers + attempts < max_connections`), и
    /// общий темп (`speed` попыток/с). Возвращает `false`, если слот или
    /// токен недоступны — адрес остаётся в очереди до следующего такта.
    pub(crate) fn try_begin_attempt_at(
        &self,
        now: Instant,
        max_connections: usize,
        speed: usize,
    ) -> bool {
        let limit = max_connections.max(1);
        let mut state = lk(&self.state);
        Self::refill(&mut state, now, speed);
        if state.peers + state.attempts >= limit || state.tokens < 1.0 {
            return false;
        }
        state.tokens -= 1.0;
        state.attempts += 1;
        state.attempts_total = state.attempts_total.saturating_add(1);
        state.recent.push_back(now);
        true
    }

    /// То же с текущим временем.
    pub(crate) fn try_begin_attempt(&self, max_connections: usize, speed: usize) -> bool {
        self.try_begin_attempt_at(Instant::now(), max_connections, speed)
    }

    /// Завершает зарезервированную исходящую попытку успешной регистрацией пира.
    ///
    /// Возвращает `false`, если глобальный лимит успел уменьшиться и места уже
    /// нет; резервирование попытки при этом уже снято.
    pub(crate) fn finish_attempt_as_peer(&self, max_connections: usize) -> bool {
        let mut state = lk(&self.state);
        state.attempts = state.attempts.saturating_sub(1);
        if state.peers >= max_connections.max(1) {
            return false;
        }
        state.peers += 1;
        true
    }

    /// Завершает резервированную попытку без пира (ошибка/таймаут).
    pub(crate) fn finish_attempt_failed(&self) {
        let mut state = lk(&self.state);
        state.attempts = state.attempts.saturating_sub(1);
    }

    /// Регистрирует входящее соединение, если есть место под глобальный лимит.
    pub(crate) fn try_register_incoming(&self, max_connections: usize) -> bool {
        let mut state = lk(&self.state);
        if state.peers + state.attempts >= max_connections.max(1) {
            return false;
        }
        state.peers += 1;
        true
    }

    /// Снимает зарегистрированного пира (сессия закрылась).
    pub(crate) fn peer_closed(&self) {
        let mut state = lk(&self.state);
        state.peers = state.peers.saturating_sub(1);
    }

    /// Снимок для диагностики.
    pub(crate) fn snapshot(&self) -> ConnectionSnapshot {
        let now = Instant::now();
        let mut state = lk(&self.state);
        Self::prune_recent(&mut state.recent, now);
        ConnectionSnapshot {
            peers: state.peers,
            attempts: state.attempts,
            attempts_last_second: state.recent.len(),
            attempts_total: state.attempts_total,
        }
    }
}

struct Inner {
    config: Arc<RwLock<EngineConfig>>,
    handles: RwLock<Vec<Arc<TorrentHandle>>>,
    next_id: AtomicU64,
    peer_id: [u8; 20],
    /// HTTP-клиент сессии; пересобирается при смене настроек (прокси).
    http: HttpClient,
    events: broadcast::Sender<EngineEvent>,
    listener: Mutex<Option<std::net::TcpListener>>,
    listen_port: u16,
    rt: RwLock<Option<tokio::runtime::Handle>>,
    background: AtomicBool,
    shutdown: Arc<AtomicBool>,
    /// Общие на сессию ведра лимитов скорости: глобальный потолок один на всех.
    limiters: Arc<SharedLimiters>,
    /// Общий лимит соединений и темп исходящих подключений на весь клиент.
    connections: Arc<SharedConnections>,
    /// Один общий исходящий UDP-сокет для uTP (лениво создаётся при первом подключении).
    utp_out: crate::utp::OutboundUtp,
    /// Проброшенные на роутере порты: нужны, чтобы снять их при остановке.
    mapping: tokio::sync::Mutex<Vec<PortMapping>>,
    /// Узел DHT сессии; поднимается и гасится вместе с настройкой `dht`.
    dht: Arc<RwLock<Option<Arc<crate::dht::Dht>>>>,
    /// Действующие глобальные лимиты с учётом расписания (общие для торрентов).
    limits_now: Arc<EffectiveLimits>,
    /// Момент создания менеджера: от него считается `uptime_secs`.
    started: Instant,
    /// Слоты на входящие рукопожатия: без них поток чужих TCP-подключений
    /// съедает память до того, как сработает лимит пиров (он действует уже
    /// после обмена handshake).
    incoming_slots: Arc<tokio::sync::Semaphore>,
}

/// Менеджер торрентов — единственная точка входа движка для Tauri-бэкенда.
pub struct TorrentManager {
    inner: Arc<Inner>,
}

impl TorrentManager {
    /// Создаёт менеджер: HTTP-клиент, слушающий TCP-сокет и тикер статистики.
    ///
    /// Может вызываться как внутри tokio-рантайма, так и из синхронного кода:
    /// фоновые задачи стартуют при первом обращении к async-методам.
    pub fn new(config: EngineConfig) -> Arc<TorrentManager> {
        let config = config.sanitized();
        let (listener, listen_port) = bind_listener(config.listen_port);
        let http = HttpClient::new(build_http(&config));
        let (events, _) = broadcast::channel(256);
        let manager = Arc::new(TorrentManager {
            inner: Arc::new(Inner {
                config: Arc::new(RwLock::new(config)),
                handles: RwLock::new(Vec::new()),
                next_id: AtomicU64::new(1),
                peer_id: peerid::generate_peer_id(),
                http,
                events,
                listener: Mutex::new(listener),
                listen_port,
                rt: RwLock::new(None),
                background: AtomicBool::new(false),
                shutdown: Arc::new(AtomicBool::new(false)),
                limiters: Arc::new(SharedLimiters::new()),
                connections: Arc::new(SharedConnections::new()),
                utp_out: crate::utp::OutboundUtp::default(),
                mapping: tokio::sync::Mutex::new(Vec::new()),
                dht: Arc::new(RwLock::new(None)),
                limits_now: Arc::new(EffectiveLimits::default()),
                started: Instant::now(),
                incoming_slots: Arc::new(tokio::sync::Semaphore::new(INCOMING_HANDSHAKES)),
            }),
        });
        // Расписание может быть активным уже на старте: считаем лимиты сразу,
        // не дожидаясь первого тика.
        update_schedule_limits(&manager.inner);
        manager.ensure_background();
        manager
    }

    /// Текущая конфигурация.
    pub fn config(&self) -> EngineConfig {
        rd(&self.inner.config).clone()
    }

    /// Пересобирает очередь активных торрентов по текущим лимитам.
    fn schedule(&self) {
        schedule(&self.inner);
    }

    /// Применяет новую конфигурацию (каталог, лимиты, порт для новых сессий).
    pub fn set_config(&self, config: EngineConfig) {
        let previous = rd(&self.inner.config).clone();
        let config = config.sanitized();
        // Смена прокси касается всех HTTP-запросов сессии: собираем клиента
        // заново, уже созданные торренты увидят его через общий слот.
        if previous.proxy != config.proxy {
            self.inner.http.replace(build_http(&config));
        }
        let mapping_changed = previous.port_mapping != config.port_mapping;
        let dht_changed = previous.dht != config.dht || previous.dht_port != config.dht_port;
        *wr(&self.inner.config) = config;
        // Расписание могло включиться/выключиться или сменить окно: лимиты
        // пересчитываем сразу, не дожидаясь тика.
        update_schedule_limits(&self.inner);
        // Лимиты активных торрентов могли поменяться — сразу пересобираем очередь.
        self.schedule();
        // Проброс порта и DHT перезапускаем только при изменении их настроек:
        // иначе каждое сохранение любого параметра заново запускало бы SSDP-
        // поиск роутера и DHT-бутстрап (лишний шум в сети).
        if let Some(runtime) = rd(&self.inner.rt).clone() {
            if mapping_changed {
                let inner = self.inner.clone();
                runtime.spawn(async move { refresh_port_mapping(&inner).await });
            }
            if dht_changed {
                let inner = self.inner.clone();
                runtime.spawn(async move { refresh_dht(&inner).await });
            }
        }
    }

    /// Порт, на котором движок слушает входящие подключения (0 — не слушает).
    pub fn listen_port(&self) -> u16 {
        self.inner.listen_port
    }

    /// Добавляет торрент из содержимого `.torrent`.
    pub async fn add_file(
        &self,
        data: Vec<u8>,
        save_path: Option<PathBuf>,
    ) -> Result<u64, EngineError> {
        self.add_file_with(
            data,
            AddOptions {
                save_path,
                files: None,
                content_layout: None,
            },
        )
        .await
    }

    /// Добавляет торрент из содержимого `.torrent` с выбором файлов.
    pub async fn add_file_with(&self, data: Vec<u8>, opts: AddOptions) -> Result<u64, EngineError> {
        self.add_file_with_mode(data, opts, true).await
    }

    /// Как [TorrentManager::add_file_with], но без автоматической проверки
    /// уже лежащих на диске данных (D22).
    ///
    /// Нужно восстановлению сессии: оно само применяет карту кусков или
    /// запускает проверку. С авто-проверкой обе ветки читали бы весь торрент
    /// с диска дважды.
    pub async fn add_file_without_recheck(
        &self,
        data: Vec<u8>,
        opts: AddOptions,
    ) -> Result<u64, EngineError> {
        self.add_file_with_mode(data, opts, false).await
    }

    async fn add_file_with_mode(
        &self,
        data: Vec<u8>,
        opts: AddOptions,
        auto_recheck: bool,
    ) -> Result<u64, EngineError> {
        self.ensure_background();
        let meta = Metainfo::parse(&data).map_err(|err| EngineError::Metainfo(err.to_string()))?;
        // Выбор проверяем до добавления: пустой или кривой список индексов
        // не должен оставлять «полуторрент» в списке.
        let selection = Selection::from_files(&meta.info, opts.files.as_deref())
            .ok_or(EngineError::Selection)?;
        let hash = meta.info_hash;
        if self.find_by_hash(hash).is_some() {
            return Err(EngineError::Duplicate(hash.to_hex()));
        }
        let dir = opts.save_path.unwrap_or_else(|| self.config().download_dir);
        let layout = opts.content_layout.unwrap_or(self.config().content_layout);
        // D22: проверяем готовые данные до создания хранилища — предвыделение
        // создаёт файлы нужного размера, и после него «готовым» выглядит любой.
        let existing = layout_paths(&meta.info.name, &meta.info.files, layout)
            .iter()
            .any(|relative| dir.join(relative).exists());
        let name = meta.info.name.clone();
        let handle = self.make_handle(hash, None, name.clone(), dir, TorrentState::Queued, layout);
        *wr(&handle.selection) = selection;
        self.push_handle(handle.clone())?;
        if let Err(message) = torrent::install(&handle, meta) {
            self.drop_handle(handle.id);
            return Err(EngineError::Io(message));
        }
        let _ = self.inner.events.send(EngineEvent::Added {
            id: handle.id,
            name,
        });
        // Лимит активных торрентов мог быть уже исчерпан — новый встанет в очередь.
        self.schedule();
        // D22: готовые данные на диске (наличие проверено до создания хранилища).
        if existing && auto_recheck {
            // Рантайм создаёт задача запуска — проверку ставим в очередь.
            tokio::spawn(Self::recheck_when_ready(self.inner.clone(), handle.clone()));
        }
        Ok(handle.id)
    }

    /// Добавляет торрент по magnet-ссылке; метаданные подтягиваются у пиров.
    pub async fn add_magnet(
        &self,
        link: &str,
        save_path: Option<PathBuf>,
    ) -> Result<u64, EngineError> {
        self.add_magnet_with(
            link,
            AddOptions {
                save_path,
                files: None,
                content_layout: None,
            },
        )
        .await
    }

    /// Добавляет торрент по magnet-ссылке с выбором файлов.
    ///
    /// Список файлов применится, когда придут метаданные; пустой список —
    /// сразу ошибка [`EngineError::Selection`].
    pub async fn add_magnet_with(&self, link: &str, opts: AddOptions) -> Result<u64, EngineError> {
        self.ensure_background();
        if matches!(&opts.files, Some(files) if files.is_empty()) {
            return Err(EngineError::Selection);
        }
        let magnet =
            crate::magnet::parse(link).map_err(|err| EngineError::Magnet(err.to_string()))?;
        let hash = magnet.info_hash;
        if self.find_by_hash(hash).is_some() {
            return Err(EngineError::Duplicate(hash.to_hex()));
        }
        let dir = opts.save_path.unwrap_or_else(|| self.config().download_dir);
        let layout = opts.content_layout.unwrap_or(self.config().content_layout);
        let name = magnet.display_name.clone().unwrap_or_else(|| hash.to_hex());
        let handle = self.make_handle(
            hash,
            Some(magnet),
            name.clone(),
            dir,
            TorrentState::Metadata,
            layout,
        );
        *lk(&handle.pending_files) = opts.files;
        self.push_handle(handle.clone())?;
        let _ = self.inner.events.send(EngineEvent::Added {
            id: handle.id,
            name,
        });
        // Очередь решает, искать ли метаданные прямо сейчас.
        self.schedule();
        if !handle.flags.paused() {
            torrent::start_metadata_fetch(&handle);
        }
        Ok(handle.id)
    }

    /// Меняет набор выбранных файлов уже добавленного торрента.
    ///
    /// Пересчитываются нужные куски, невыбранные возвращаются в пул, статус и
    /// событие `StateChanged` обновляются. Скачанные файлы остаются на диске.
    pub fn set_file_selection(&self, id: u64, files: Vec<usize>) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        if files.is_empty() {
            return Err(EngineError::Selection);
        }
        let meta = rd(&handle.meta).clone();
        match meta {
            Some(meta) => {
                let selection = Selection::from_files(&meta.info, Some(&files))
                    .ok_or(EngineError::Selection)?;
                apply_selection(&handle, selection);
            }
            None => {
                // Метаданные ещё не получены: запоминаем выбор до установки.
                *lk(&handle.pending_files) = Some(files);
                *lk(&handle.pending_priorities) = None;
            }
        }
        // Новый набор файлов может завершить торрент (или снова его запустить).
        self.schedule();
        Ok(())
    }

    /// Задаёт приоритеты загрузки для всех файлов торрента.
    ///
    /// Длина списка должна совпадать с числом файлов. Приоритет `Skip` исключает
    /// файл из загрузки так же, как снятая галочка в [`Self::set_file_selection`];
    /// высокий приоритет заставляет качать куски этого файла первыми.
    ///
    /// Метаданные magnet-ссылки могли ещё не прийти: тогда приоритеты
    /// сохраняются и применяются сразу после их получения.
    pub fn set_file_priorities(
        &self,
        id: u64,
        priorities: Vec<FilePriority>,
    ) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        let meta = rd(&handle.meta).clone();
        match meta {
            Some(meta) => {
                let selection = Selection::from_priorities(&meta.info, &priorities)
                    .ok_or(EngineError::Selection)?;
                apply_selection(&handle, selection);
            }
            None => {
                // Приоритеты применятся при установке метаданных и важнее
                // списка файлов, заданного при добавлении.
                *lk(&handle.pending_files) = None;
                *lk(&handle.pending_priorities) = Some(priorities);
            }
        }
        self.schedule();
        Ok(())
    }

    /// Задаёт локальные лимиты скорости торрента, КиБ/с (0 — без ограничения).
    ///
    /// Действующий лимит — минимум из глобального и локального.
    pub fn set_limits(&self, id: u64, down_kib: u32, up_kib: u32) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        *wr(&handle.limits) = Limits { down_kib, up_kib };
        Ok(())
    }

    /// Включает или выключает последовательную загрузку торрента.
    ///
    /// Работает и для magnet-ссылки без метаданных: настройка применится, как
    /// только появится рантайм.
    pub fn set_sequential(&self, id: u64, on: bool) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        handle.sequential.store(on, Ordering::Relaxed);
        if let Some(runtime) = handle.runtime_clone() {
            runtime.set_sequential(on);
        }
        Ok(())
    }

    /// Готов ли рантайм торрента (метаданные получены).
    ///
    /// Для magnet-ссылки до получения метаданных возвращает `false`: карту
    /// кусков в этот момент применить нельзя, её нужно отложить.
    pub fn runtime_ready(&self, id: u64) -> bool {
        self.find(id)
            .map(|handle| handle.runtime_clone().is_some())
            .unwrap_or(false)
    }

    /// Трекеры торрента в порядке метаданных с добавленными вручную в конце.
    pub fn trackers(&self, id: u64) -> Result<Vec<String>, EngineError> {
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        let trackers = rd(&handle.stats.trackers).clone();
        Ok(trackers)
    }

    /// Заменяет список трекеров торрента и сразу объявляется им.
    ///
    /// Пустой список разрешён: тогда пиры ищутся через DHT и PEX.
    pub fn set_trackers(&self, id: u64, urls: Vec<String>) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        let trackers = normalize_trackers(urls)?;
        handle.stats.set_trackers(trackers);
        if let Some(runtime) = handle.runtime_clone() {
            runtime.refresh_trackers();
        }
        Ok(())
    }

    /// Немедленно объявляется всем трекерам торрента.
    pub fn reannounce(&self, id: u64) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        if rd(&handle.stats.trackers).is_empty() {
            return Err(EngineError::InvalidInput("нет трекеров".to_string()));
        }
        if let Some(runtime) = handle.runtime_clone() {
            runtime.wake_announcer();
        }
        Ok(())
    }

    /// Записывает суммарные счётчики обмена, восстановленные из сессии (1.9).
    ///
    /// Без этого после перезапуска отданное и скачанное начинали с нуля:
    /// коэффициент раздачи обнулялся, а статистика торрента выглядела так,
    /// будто трафик исчез.
    pub fn set_transfer_totals(
        &self,
        id: u64,
        uploaded: u64,
        downloaded: u64,
    ) -> Result<(), EngineError> {
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        handle.stats.uploaded.store(uploaded, Ordering::Relaxed);
        handle.stats.downloaded.store(downloaded, Ordering::Relaxed);
        // Скорость считаем от восстановленного счётчика, а не от нуля (D25).
        handle.stats.reset_rate_baseline(uploaded);
        Ok(())
    }

    /// Сводка состояния движка для окна диагностики.
    pub fn diagnostics(&self) -> Diagnostics {
        let config = self.config();
        let dht = rd(&self.inner.dht).clone();
        let dht_nodes = dht.as_ref().map_or(0, |dht| dht.stats().nodes);
        // Замок могут держать обновление проброса: лучше показать «нет данных»,
        // чем заблокировать поток интерфейса.
        let mapped_external = match self.inner.mapping.try_lock() {
            Ok(mappings) => mappings
                .first()
                .map(|mapping| format!("{}:{}", mapping.gateway, mapping.external_port)),
            Err(_) => None,
        };
        let totals = self.totals();
        let conn = self.inner.connections.snapshot();
        let mut diagnostics = Diagnostics {
            listen_port: self.inner.listen_port,
            dht: config.dht,
            dht_port: config.dht_port,
            dht_nodes,
            pex: config.pex,
            web_seeds: config.web_seeds,
            proxy: config.proxy.clone(),
            port_mapping: config.port_mapping,
            mapped_external,
            schedule_enabled: config.schedule_enabled,
            schedule_from_min: config.schedule_from_min,
            schedule_to_min: config.schedule_to_min,
            schedule_active: self.inner.limits_now.schedule_active(),
            download_limit_kib: self.inner.limits_now.down_kib(),
            upload_limit_kib: self.inner.limits_now.up_kib(),
            sequential: config.sequential,
            torrents: totals.torrents as usize,
            active: totals.active as usize,
            peers: 0,
            connections: conn.peers,
            connecting: conn.attempts,
            global_max_connections: config.global_max_connections,
            connection_speed: config.connection_speed,
            dial_attempts_per_sec: conn.attempts_last_second,
            dial_attempts_total: conn.attempts_total,
            pending_candidates: 0,
            download_bps: totals.down_rate.max(0.0) as u64,
            upload_bps: totals.up_rate.max(0.0) as u64,
            uptime_secs: self.inner.started.elapsed().as_secs(),
        };
        for handle in self.handles() {
            diagnostics.peers += handle.stats.peers_connected.load(Ordering::Relaxed) as usize;
            if let Some(runtime) = handle.runtime_clone() {
                diagnostics.pending_candidates += runtime.pending_len();
            }
        }
        diagnostics
    }

    /// Разбирает `.torrent` и отдаёт метаданные для окна добавления.
    ///
    /// Ничего не добавляет в список торрентов.
    pub fn preview_file(data: &[u8]) -> Result<TorrentPreview, EngineError> {
        let meta = Metainfo::parse(data).map_err(|err| EngineError::Metainfo(err.to_string()))?;
        Ok(TorrentPreview::from_metainfo(&meta))
    }

    /// Достаёт метаданные magnet-ссылки у пиров, не добавляя торрент в список.
    ///
    /// Укладывается в `timeout`; по завершении не остаётся ни задач, ни
    /// подписок — все подключения живут внутри вызова.
    pub async fn preview_magnet(
        &self,
        link: &str,
        timeout: Duration,
    ) -> Result<TorrentPreview, EngineError> {
        let magnet =
            crate::magnet::parse(link).map_err(|err| EngineError::Magnet(err.to_string()))?;
        if magnet.trackers.is_empty() {
            return Err(EngineError::Magnet(
                "в magnet-ссылке нет трекеров — метаданные взять негде".to_string(),
            ));
        }
        let deadline = Instant::now() + timeout;
        let fetch = peer::MetadataFetch {
            info_hash: magnet.info_hash,
            peer_id: self.inner.peer_id,
            timeout,
        };
        let mut candidates: Vec<SocketAddr> = Vec::new();
        // Снимок HTTP-клиента: прокси берётся из настроек на момент вызова.
        let http = self.inner.http.get().map_err(EngineError::Io)?;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if candidates.is_empty() {
                for url in magnet.trackers.iter().take(5) {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    let request = AnnounceRequest {
                        info_hash: magnet.info_hash,
                        peer_id: self.inner.peer_id,
                        port: self.inner.listen_port,
                        uploaded: 0,
                        downloaded: 0,
                        left: 16 * 1024,
                        event: Some(AnnounceEvent::Started),
                        num_want: Some(ANNOUNCE_NUM_WANT),
                        key: None,
                    };
                    let response =
                        tokio::time::timeout(left, tracker::announce(&http, url, &request, left))
                            .await;
                    if let Ok(Ok(response)) = response {
                        for peer in response.peers {
                            let addr = SocketAddr::new(peer.ip, peer.port);
                            if peer.port != 0
                                && !peer.ip.is_unspecified()
                                && !candidates.contains(&addr)
                            {
                                candidates.push(addr);
                            }
                        }
                    }
                }
                candidates.truncate(64);
            }
            let mut received: Option<Vec<u8>> = None;
            while let Some(addr) = candidates.pop() {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let fetched = tokio::time::timeout(left, peer::fetch_metadata(&fetch, addr)).await;
                if let Ok(Ok(raw)) = fetched {
                    received = Some(raw);
                    break;
                }
            }
            if let Some(raw) = received {
                let meta = Metainfo::from_raw_info(
                    &raw,
                    magnet.trackers.clone(),
                    magnet.display_name.as_deref(),
                )
                .map_err(|err| EngineError::Metainfo(err.to_string()))?;
                if meta.info_hash != magnet.info_hash {
                    return Err(EngineError::Metainfo(
                        "метаданные не совпали с info-hash".to_string(),
                    ));
                }
                return Ok(TorrentPreview::from_metainfo(&meta));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left.min(Duration::from_secs(3))).await;
        }
        Err(EngineError::Io(
            "не удалось получить метаданные за отведённое время".to_string(),
        ))
    }

    /// Ставит торрент на паузу (соединения закрываются, данные сохраняются).
    pub fn pause(&self, id: u64) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        handle.pause_for_user();
        // Слот освободился — его получит следующий в очереди.
        self.schedule();
        Ok(())
    }

    /// Снимает торрент с паузы.
    pub fn resume(&self, id: u64) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        // Сначала снимаем ошибку: иначе планировщик считает торрент нерабочим.
        handle.revive();
        handle.flags.set_user_paused(false);
        // Ручное возобновление обнуляет лимит раздачи: сид получает новый отрезок.
        handle.seed_meter.reset();
        if let Some(runtime) = handle.runtime_clone() {
            runtime.wake_announcer();
        }
        // Дальше решает планировщик: активных торрентов может быть уже достаточно,
        // и тогда торрент подождёт в очереди.
        self.schedule();
        Ok(())
    }

    /// Пауза для всех торрентов.
    pub fn pause_all(&self) {
        self.ensure_background();
        for handle in self.handles() {
            handle.pause_for_user();
        }
        self.schedule();
    }

    /// Снимает с паузы все торренты.
    pub fn resume_all(&self) {
        self.ensure_background();
        for handle in self.handles() {
            handle.revive();
            handle.flags.set_user_paused(false);
            // Как и одиночное возобновление: лимит раздачи начинается заново.
            handle.seed_meter.reset();
            if let Some(runtime) = handle.runtime_clone() {
                runtime.wake_announcer();
            }
        }
        // Очередь распределит слоты по тем же правилам, что и при старте.
        self.schedule();
    }

    /// Перепроверяет скачанные данные торрента по SHA-1.
    ///
    /// На время проверки торрент переходит в [`TorrentState::Checking`], обмен с
    /// пирами останавливается, прогресс виден в `pieces_have`. По завершении
    /// состояние выбирается по фактически найденным кускам: недостающие нужные
    /// данные докачиваются, полностью готовый торрент раздаётся или попадает в
    /// завершённые. Пользовательская пауза при этом не снимается.
    pub fn recheck(&self, id: u64) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        let Some(runtime) = handle.runtime_clone() else {
            // Метаданные magnet ещё не получены — проверять нечего.
            return Err(EngineError::NotReady);
        };
        if handle.flags.checking() {
            // Проверка уже идёт: повторный вызов ничего не ломает.
            return Ok(());
        }
        handle.flags.set_checking(true);
        // Обмен останавливаем: проверяем то, что уже лежит на диске. Файлы при
        // этом остаются открытыми только для чтения.
        handle.flags.set_paused(true);
        handle.release_writes();
        handle.stats.pieces_have.store(0, Ordering::Relaxed);
        handle.set_state(TorrentState::Checking);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            runtime.verify_all().await;
            handle.flags.set_checking(false);
            if handle.flags.removed() || inner.shutdown.load(Ordering::Relaxed) {
                // Торрент удалили или движок останавливается — очередь не нужна.
                return;
            }
            // Проверка выставила состояние и режим файлов; очередь решает,
            // получит ли торрент слот или подождёт в `Queued`.
            schedule(&inner);
        });
        Ok(())
    }

    /// Проверяет данные, как только рантайм торрента готов.
    ///
    /// Нужно при добавлении готового торрента (D22): сразу после `add_file_with`
    /// рантайма ещё нет — его создаёт задача запуска, поэтому проверку ставим в
    /// очередь и ждём готовности.
    async fn recheck_when_ready(inner: Arc<Inner>, handle: Arc<TorrentHandle>) {
        for _ in 0..100 {
            if handle.flags.removed() || inner.shutdown.load(Ordering::Relaxed) {
                return;
            }
            if handle.flags.checking() {
                return;
            }
            let Some(runtime) = handle.runtime_clone() else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };

            handle.flags.set_checking(true);
            handle.flags.set_paused(true);
            handle.release_writes();
            handle.stats.pieces_have.store(0, Ordering::Relaxed);
            handle.set_state(TorrentState::Checking);
            runtime.verify_all().await;
            handle.flags.set_checking(false);
            if handle.flags.removed() || inner.shutdown.load(Ordering::Relaxed) {
                return;
            }
            schedule(&inner);
            return;
        }
    }

    /// Отдаёт карту проверенных кусков для быстрого возобновления.    /// Отдаёт карту проверенных кусков для быстрого возобновления.
    ///
    /// `NotReady`, пока нет метаданных (magnet) или рантайма (торрент ещё ни
    /// разу не запускался): в этом случае сохранять нечего, и после перезапуска
    /// торрент проверится хэшами.
    pub fn resume_data(&self, id: u64) -> Result<ResumeData, EngineError> {
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        handle.resume_data().ok_or(EngineError::NotReady)
    }

    /// Применяет карту кусков, не читая диск.
    ///
    /// Вызывать только когда вызывающая сторона убедилась, что файлы на диске
    /// не менялись с момента сохранения карты (размер и mtime всех файлов).
    /// Иначе используйте [`TorrentManager::recheck`]: он проверяет SHA-1 и
    /// восстанавливает карту по факту.
    ///
    /// Обмен с пирами на время применения останавливается, недоделанные куски
    /// выбрасываются, состояние и режим файлов выставляются по новой карте.
    pub fn apply_resume(&self, id: u64, data: &ResumeData) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        handle
            .apply_resume(data)
            .map_err(EngineError::InvalidInput)?;
        self.schedule();
        Ok(())
    }
    /// Удаляет торрент; при `delete_files` чистит скачанные файлы в каталоге.
    pub async fn remove(&self, id: u64, delete_files: bool) -> Result<(), EngineError> {
        self.ensure_background();
        let handle = self.find(id).ok_or(EngineError::NotFound(id))?;
        handle.flags.set_removed();
        handle.flags.set_paused(true);
        // Сначала закрываем дескрипторы файлов, и только потом удаляем их.
        // Пока Storage держит File (а его может удерживать фоновый рантайм,
        // сессия или задача проверки), Windows с FILE_SHARE_DELETE лишь
        // помечает файл удалённым: место на диске не освобождается до выхода
        // из клиента. `close_files()` дропает все File синхронно и запрещает
        // поздним задачам заново открыть/пересоздать удалённый файл.
        let paths = if let Some(runtime) = handle.runtime_clone() {
            let mut storage = lk(&runtime.storage);
            let _ = storage.flush();
            let paths = storage.close_files();
            drop(storage);
            paths
        } else if delete_files {
            if let Some(meta) = rd(&handle.meta).clone() {
                // У magnet без рантайма дескрипторов нет. Пути берём из
                // раскладки и проверяем `join_safe`: «сырые» `file.path` из
                // метаданных могли содержать `..` и вывести удаление за
                // каталог загрузки.
                layout_paths(&meta.info.name, &meta.info.files, handle.content_layout)
                    .into_iter()
                    .filter_map(|relative| {
                        crate::storage::join_safe(&handle.save_dir, &relative).ok()
                    })
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        if delete_files {
            let mut removed = Vec::new();
            for path in paths {
                if std::fs::remove_file(&path).is_ok() {
                    removed.push(path);
                }
            }
            prune_empty_parents(&handle.save_dir, &removed);
        }
        self.drop_handle(id);
        let _ = self.inner.events.send(EngineEvent::Removed { id });
        // Освободившийся слот достаётся следующему в очереди.
        self.schedule();
        Ok(())
    }

    /// Снимок всех торрентов (сортировка по времени добавления).
    pub fn snapshot(&self) -> Vec<TorrentSnapshot> {
        self.ensure_background();
        let mut handles = self.handles();
        handles.sort_by_key(|handle| (handle.added_at, handle.id));
        handles.iter().map(|handle| handle.snapshot()).collect()
    }

    /// Суммарные показатели.
    pub fn totals(&self) -> GlobalTotals {
        self.ensure_background();
        let mut totals = GlobalTotals::default();
        for handle in self.handles() {
            totals.torrents += 1;
            let state = handle.effective_state();
            if matches!(
                state,
                TorrentState::Downloading | TorrentState::Seeding | TorrentState::Metadata
            ) {
                totals.active += 1;
            }
            totals.down_rate += load_f64(&handle.stats.down_rate);
            totals.up_rate += load_f64(&handle.stats.up_rate);
            totals.downloaded_bytes += handle.stats.downloaded.load(Ordering::Relaxed);
            totals.uploaded_bytes += handle.stats.uploaded.load(Ordering::Relaxed);
        }
        totals
    }

    /// Останавливает все задачи и сбрасывает буферы на диск.
    pub async fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        for handle in self.handles() {
            handle.flags.set_paused(true);
            if let Some(runtime) = handle.runtime_clone() {
                let storage = lk(&runtime.storage);
                let _ = storage.flush();
            }
        }
        // Ждём, пока циклы заметят флаг: приём входящих опрашивает его раз в
        // 100 мс, после выхода сокет закрывается и порт снова свободен.
        tokio::time::sleep(Duration::from_millis(250)).await;
        // Проброс снимаем, пока менеджер ещё жив: флаг остановки уже поднят,
        // поэтому `refresh_port_mapping` только удаляет записи с роутера.
        refresh_port_mapping(&self.inner).await;
        // DHT гасим явно: узел держит UDP-сокет и свои задачи.
        refresh_dht(&self.inner).await;
    }

    /// Подписка на события движка.
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.inner.events.subscribe()
    }

    // -- внутреннее ---------------------------------------------------------

    fn handles(&self) -> Vec<Arc<TorrentHandle>> {
        rd(&self.inner.handles).clone()
    }

    fn find(&self, id: u64) -> Option<Arc<TorrentHandle>> {
        self.handles().into_iter().find(|handle| handle.id == id)
    }

    /// info-hash торрента по идентификатору, если он известен движку.
    ///
    /// В отличие от `snapshot()`, отвечает сразу после `add_*`: снимок
    /// собирается асинхронно, и сессия успевала записать в файл пустой хеш.
    pub fn info_hash(&self, id: u64) -> Option<String> {
        self.find(id).map(|handle| handle.info_hash.to_hex())
    }

    fn find_by_hash(&self, hash: InfoHash) -> Option<Arc<TorrentHandle>> {
        self.handles()
            .into_iter()
            .find(|handle| handle.info_hash == hash)
    }

    fn make_handle(
        &self,
        hash: InfoHash,
        magnet: Option<Magnet>,
        name: String,
        save_dir: PathBuf,
        state: TorrentState,
        content_layout: ContentLayout,
    ) -> Arc<TorrentHandle> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let stats = Arc::new(Stats::new(name, state));
        if let Some(magnet) = &magnet {
            stats.set_trackers(magnet.trackers.clone());
        }
        let limits = Arc::new(RwLock::new(Limits::default()));
        Arc::new(TorrentHandle {
            id,
            info_hash: hash,
            magnet,
            stats,
            flags: Arc::new(Flags::default()),
            env: Env {
                peer_id: self.inner.peer_id,
                http: self.inner.http.clone(),
                config: self.inner.config.clone(),
                port: self.inner.listen_port,
                events: self.inner.events.clone(),
                shutdown: self.inner.shutdown.clone(),
                limits: limits.clone(),
                shared: self.inner.limiters.clone(),
                connections: self.inner.connections.clone(),
                utp_out: self.inner.utp_out.clone(),
                dht: self.inner.dht.clone(),
                now: self.inner.limits_now.clone(),
            },
            added_at: now_unix(),
            save_dir,
            content_layout,
            meta: RwLock::new(None),
            runtime: Mutex::new(None),
            selection: RwLock::new(Selection::empty()),
            limits,
            pending_files: Mutex::new(None),
            pending_priorities: Mutex::new(None),
            seed_meter: SeedMeter::default(),
            sequential: AtomicBool::new(rd(&self.inner.config).sequential),
        })
    }

    fn push_handle(&self, handle: Arc<TorrentHandle>) -> Result<(), EngineError> {
        wr(&self.inner.handles).push(handle);
        Ok(())
    }

    fn drop_handle(&self, id: u64) {
        wr(&self.inner.handles).retain(|handle| handle.id != id);
    }

    fn current_handle(&self) -> Option<tokio::runtime::Handle> {
        if let Some(handle) = rd(&self.inner.rt).clone() {
            return Some(handle);
        }
        let handle = tokio::runtime::Handle::try_current().ok()?;
        *wr(&self.inner.rt) = Some(handle.clone());
        Some(handle)
    }

    /// Лениво поднимает тикер статистики и цикл приёма входящих подключений.
    fn ensure_background(&self) {
        if self.inner.background.load(Ordering::SeqCst) {
            return;
        }
        let Some(runtime) = self.current_handle() else {
            return;
        };
        if self.inner.background.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.inner.clone();
        runtime.spawn(async move { ticker_loop(inner).await });
        let inner = self.inner.clone();
        runtime.spawn(async move { accept_loop(inner).await });
        // Проброс порта на роутере — в фоне: UPnP-обнаружение не должно
        // задерживать возврат из `new`/первого вызова движка.
        let inner = self.inner.clone();
        runtime.spawn(async move { refresh_port_mapping(&inner).await });
        let inner = self.inner.clone();
        runtime.spawn(async move { refresh_dht(&inner).await });
    }
}

/// Пытается занять порт; при неудаче берёт любой свободный.
fn bind_listener(port: u16) -> (Option<std::net::TcpListener>, u16) {
    let attempt = |port: u16| std::net::TcpListener::bind(("0.0.0.0", port)).ok();
    let mut listener = attempt(port);
    if listener.is_none() && port != 0 {
        listener = attempt(0);
    }
    match listener {
        Some(listener) => {
            let actual = listener.local_addr().map(|addr| addr.port()).unwrap_or(0);
            let _ = listener.set_nonblocking(true);
            (Some(listener), actual)
        }
        None => (None, 0),
    }
}

/// Держит проброс порта в соответствии с текущими настройками.
///
/// Вызывается при старте, при смене настроек и при остановке; повторные
/// вызовы идемпотентны. UPnP/NAT-PMP — best effort: если роутер молчит или
/// проброс запрещён, движок просто работает без него и ошибку не сообщает.
async fn refresh_port_mapping(inner: &Arc<Inner>) {
    let config = rd(&inner.config).clone();
    let port = inner.listen_port;
    let mut mapping = inner.mapping.lock().await;
    let want = config.port_mapping && port != 0 && !inner.shutdown.load(Ordering::SeqCst);
    if !want {
        for item in mapping.drain(..) {
            crate::port_map::unmap_port(&item).await;
        }
        return;
    }
    if !mapping.is_empty() {
        return;
    }
    // Пробрасываем именно TCP: входящие соединения пиров приходят по нему.
    if let Some(item) =
        crate::port_map::map_port(port, MappingProtocol::Tcp, PORT_MAP_LIFETIME_SECS).await
    {
        mapping.push(item);
    }
}

/// Поднимает или гасит узел DHT под текущую настройку.
///
/// Узел один на сессию: его порт и bootstrap-адреса одни для всех торрентов,
/// а поиск идёт по конкретным `info_hash`. Если UDP-порт занят, DHT просто
/// не поднимается — торренты продолжают работать через трекеры и PEX.
async fn refresh_dht(inner: &Arc<Inner>) {
    let config = rd(&inner.config).clone();
    let running = rd(&inner.dht).clone();
    if !config.dht || inner.shutdown.load(Ordering::SeqCst) {
        if let Some(node) = running {
            node.shutdown().await;
        }
        *wr(&inner.dht) = None;
        return;
    }
    if running.is_some() {
        return;
    }
    let node = Arc::new(crate::dht::Dht::new(crate::dht::DhtConfig {
        port: config.dht_port,
        ..Default::default()
    }));
    if node.start().await.is_ok() {
        *wr(&inner.dht) = Some(node);
    }
}

async fn ticker_loop(inner: Arc<Inner>) {
    let mut tick = tokio::time::interval(STATS_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if inner.shutdown.load(Ordering::Relaxed) {
            break;
        }
        // Расписание ограничений: лимиты пересчитываются каждый тик, но
        // записываются только при изменении — счётчики полос не сбрасываются.
        update_schedule_limits(&inner);
        let handles: Vec<Arc<TorrentHandle>> = rd(&inner.handles).clone();
        for handle in handles {
            handle.tick();
        }
        // Состояние могло измениться само (торрент докачался, проверка
        // завершилась) — очередь пересобирается на каждом тике.
        schedule(&inner);
    }
}

async fn accept_loop(inner: Arc<Inner>) {
    let listener = lk(&inner.listener).take();
    let Some(listener) = listener else {
        return;
    };
    let _ = listener.set_nonblocking(true);
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(_) => return,
    };
    // uTP слушает тот же порт, что TCP: трекер отдаёт один адрес, и клиенты
    // вправе прийти по любому транспорту (BEP 29). Если UDP-порт занят или
    // uTP выключен, торренты продолжают работать по TCP.
    if rd(&inner.config).utp && inner.listen_port != 0 {
        let utp_inner = inner.clone();
        tokio::spawn(async move {
            let bind = SocketAddr::from(([0, 0, 0, 0], utp_inner.listen_port));
            match crate::utp::UtpListener::start(bind).await {
                Ok((_addr, mut incoming)) => {
                    while let Some(stream) = incoming.recv().await {
                        let Ok(slot) = utp_inner.incoming_slots.clone().try_acquire_owned() else {
                            continue;
                        };
                        let inner = utp_inner.clone();
                        tokio::spawn(async move { handle_utp_incoming(inner, stream, slot).await });
                    }
                }
                Err(err) => eprintln!("[torrenta] uTP не запустился: {err}"),
            }
        });
    }
    loop {
        if inner.shutdown.load(Ordering::Relaxed) {
            break;
        }
        // Короткий тайм-аут вместо вечного ожидания: иначе при остановке
        // движка сокет остаётся занятым и порт не освобождается.
        let incoming = tokio::select! {
            accepted = listener.accept() => Some(accepted),
            _ = tokio::time::sleep(Duration::from_millis(100)) => None,
        };
        match incoming {
            Some(Ok((stream, addr))) => {
                // Слот на рукопожатие: при потоке подключений лишние сразу
                // закрываются, не занимая задачу и память.
                let Ok(slot) = inner.incoming_slots.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let inner = inner.clone();
                tokio::spawn(async move { handle_incoming(inner, stream, addr, slot).await });
            }
            Some(Err(_)) => tokio::time::sleep(Duration::from_millis(300)).await,
            None => {}
        }
    }
    // Сокет освобождается вместе с `listener` здесь же.
}

async fn handle_incoming(
    inner: Arc<Inner>,
    mut stream: TcpStream,
    addr: SocketAddr,
    slot: tokio::sync::OwnedSemaphorePermit,
) {
    let _ = stream.set_nodelay(true);
    // Определяем протокол по первым байтам, не забирая их из сокета: открытый
    // BitTorrent начинается с 0x13 "BitTorrent protocol", а MSE — со случайного
    // DH-ключа, поэтому различить их можно только по полному префиксу.
    let mut peek_buf = [0u8; 20];
    let mut peeked = 0usize;
    for _ in 0..200 {
        match tokio::time::timeout(Duration::from_millis(50), stream.peek(&mut peek_buf)).await {
            Ok(Ok(count)) if count >= 20 => {
                peeked = count;
                break;
            }
            Ok(Ok(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
            _ => break,
        }
    }
    let plain = peeked >= 20 && peek_buf[0] == 19 && &peek_buf[1..20] == b"BitTorrent protocol";
    if plain {
        let mut buf = [0u8; 68];
        if read_exact_timeout(&mut stream, &mut buf, Duration::from_secs(10))
            .await
            .is_err()
        {
            return;
        }
        let remote = match Handshake::parse(&buf) {
            Ok(remote) => remote,
            Err(_) => return,
        };
        // Рукопожатие завершено: слот свободен, дальше соединение учитывает
        // лимит пиров самого торрента.
        drop(slot);
        dispatch_incoming(inner, addr, stream, remote).await;
        return;
    }

    // Всё остальное считаем MSE/PE (как режим 3 из спецификации: любое
    // входящее соединение — попытка шифрованного рукопожатия).
    let (provide, require) = {
        let mode = rd(&inner.config).encryption;
        (mode.provide(), mode.required())
    };
    let known: Vec<InfoHash> = rd(&inner.handles)
        .iter()
        .map(|handle| handle.info_hash)
        .collect();
    let handshake = match crate::mse::accept(stream, &known, provide, require).await {
        Ok(handshake) => handshake,
        Err(_) => return,
    };
    let mut stream = handshake.stream;
    let mut buf = [0u8; 68];
    if read_exact_timeout(&mut stream, &mut buf, Duration::from_secs(10))
        .await
        .is_err()
    {
        return;
    }
    let remote = match Handshake::parse(&buf) {
        Ok(remote) => remote,
        Err(_) => return,
    };
    // Рукопожатие завершено: слот свободен, дальше соединение учитывает
    // лимит пиров самого торрента.
    drop(slot);
    dispatch_incoming(inner, addr, stream, remote).await;
}

/// Входящее uTP-соединение: те же правила, что для TCP, но поток нельзя
/// «подсмотреть», поэтому первые 20 байт читаются и передаются в разбор.
async fn handle_utp_incoming(
    inner: Arc<Inner>,
    mut stream: crate::utp::UtpStream,
    slot: tokio::sync::OwnedSemaphorePermit,
) {
    let addr = stream.peer_addr();
    let mut head = [0u8; 20];
    if read_exact_timeout(&mut stream, &mut head, Duration::from_secs(10))
        .await
        .is_err()
    {
        return;
    }
    let plain = head[0] == 19 && &head[1..20] == b"BitTorrent protocol";
    if plain {
        let mut buf = [0u8; 68];
        buf[..20].copy_from_slice(&head);
        if read_exact_timeout(&mut stream, &mut buf[20..], Duration::from_secs(10))
            .await
            .is_err()
        {
            return;
        }
        let remote = match Handshake::parse(&buf) {
            Ok(remote) => remote,
            Err(_) => return,
        };
        // Рукопожатие завершено: слот свободен, дальше соединение учитывает
        // лимит пиров самого торрента.
        drop(slot);
        dispatch_incoming(inner, addr, stream, remote).await;
        return;
    }
    let (provide, require) = {
        let mode = rd(&inner.config).encryption;
        (mode.provide(), mode.required())
    };
    let known: Vec<InfoHash> = rd(&inner.handles)
        .iter()
        .map(|handle| handle.info_hash)
        .collect();
    let handshake =
        match crate::mse::accept_with_prefix(stream, &known, provide, require, head.to_vec()).await
        {
            Ok(handshake) => handshake,
            Err(_) => return,
        };
    let mut stream = handshake.stream;
    let mut buf = [0u8; 68];
    if read_exact_timeout(&mut stream, &mut buf, Duration::from_secs(10))
        .await
        .is_err()
    {
        return;
    }
    let remote = match Handshake::parse(&buf) {
        Ok(remote) => remote,
        Err(_) => return,
    };
    // Рукопожатие завершено: слот свободен, дальше соединение учитывает
    // лимит пиров самого торрента.
    drop(slot);
    dispatch_incoming(inner, addr, stream, remote).await;
}

/// Передаёт соединение торренту по info-hash из handshake.
async fn dispatch_incoming<S>(inner: Arc<Inner>, addr: SocketAddr, stream: S, remote: Handshake)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let runtime = {
        let handles: Vec<Arc<TorrentHandle>> = rd(&inner.handles).clone();
        handles
            .iter()
            .find(|handle| handle.info_hash == remote.info_hash)
            .and_then(|handle| handle.runtime_clone())
    };
    let Some(runtime) = runtime else {
        return;
    };
    peer::accept(runtime, addr, stream, remote).await;
}

// ---------------------------------------------------------------------------
// Тесты
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, length: u64, offset: u64) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            length,
            offset,
        }
    }

    #[test]
    fn transfer_totals_stored_in_stats() {
        let stats = Arc::new(Stats::new("totals".to_string(), TorrentState::Seeding));
        stats.uploaded.store(1_048_576, Ordering::Relaxed);
        stats.downloaded.store(4_194_304, Ordering::Relaxed);
        assert_eq!(stats.uploaded.load(Ordering::Relaxed), 1_048_576);
        assert_eq!(stats.downloaded.load(Ordering::Relaxed), 4_194_304);
    }

    #[test]
    fn layout_original_matches_qbittorrent_semantics() {
        // Многофайловый торрент: корневая папка с именем раздачи.
        let files = [file("boot/a.bin", 10, 0), file("root/b.bin", 20, 10)];
        assert_eq!(
            layout_paths("Раздача", &files, ContentLayout::Original),
            vec!["Раздача/boot/a.bin", "Раздача/root/b.bin"]
        );
        // Однофайловый: файл лежит прямо в каталоге загрузки.
        let single = [file("movie.mkv", 100, 0)];
        assert_eq!(
            layout_paths("movie.mkv", &single, ContentLayout::Original),
            vec!["movie.mkv"]
        );
    }

    #[test]
    fn layout_subfolder_always_creates_root() {
        // Однофайловый: папка называется по имени файла без расширения.
        let single = [file("movie.mkv", 100, 0)];
        assert_eq!(
            layout_paths("movie.mkv", &single, ContentLayout::Subfolder),
            vec!["movie/movie.mkv"]
        );
        // Многофайловый: папка по имени раздачи, даже если внутри уже есть каталоги.
        let files = [file("boot/a.bin", 10, 0), file("b.bin", 20, 10)];
        assert_eq!(
            layout_paths("Раздача", &files, ContentLayout::Subfolder),
            vec!["Раздача/boot/a.bin", "Раздача/b.bin"]
        );
    }

    #[test]
    fn layout_no_subfolder_keeps_paths_as_is() {
        let files = [file("boot/a.bin", 10, 0), file("b.bin", 20, 10)];
        assert_eq!(
            layout_paths("Раздача", &files, ContentLayout::NoSubfolder),
            vec!["boot/a.bin", "b.bin"]
        );
    }

    #[test]
    fn layout_sanitizes_folder_name() {
        let files = [file("a.bin", 1, 0), file("b.bin", 1, 1)];
        // Запрещённые символы, хвостовая точка и лишние пробелы.
        assert_eq!(
            layout_paths("  Кино: сезон 1?. ", &files, ContentLayout::Subfolder)[0],
            "Кино сезон 1/a.bin"
        );
        // Зарезервированное имя Windows получает суффикс.
        assert_eq!(
            layout_paths("CON", &files, ContentLayout::Original)[0],
            "CON-torrent/a.bin"
        );
    }

    #[test]
    fn config_is_sanitized() {
        let config = EngineConfig {
            download_dir: PathBuf::new(),
            max_peers_per_torrent: 0,
            download_limit_kib: 0,
            upload_limit_kib: 0,
            listen_port: 0,
            seed_after_complete: true,
            max_active_downloads: 0,
            max_active_seeds: 0,
            ..EngineConfig::default()
        }
        .sanitized();
        assert_eq!(config.max_peers_per_torrent, 1);
        assert!(!config.download_dir.as_os_str().is_empty());
        // 0 — без ограничения, слишком большие значения подрезаются.
        assert_eq!(config.max_active_downloads, 0);
        assert_eq!(config.max_active_seeds, 0);
        // Прокси по умолчанию выключен, лимиты раздачи тоже.
        assert!(config.proxy.is_none());
        assert_eq!(config.seed_ratio_limit, 0.0);
        assert_eq!(config.seed_time_limit_min, 0);
        let huge = EngineConfig {
            max_active_downloads: 10_000,
            max_active_seeds: 10_000,
            ..config
        }
        .sanitized();
        assert_eq!(huge.max_active_downloads, MAX_ACTIVE_LIMIT);
        assert_eq!(huge.max_active_seeds, MAX_ACTIVE_LIMIT);
    }

    #[test]
    fn config_sanitizes_proxy_and_seed_limits() {
        let base = EngineConfig::default();
        for bad in ["ftp://host:21", "socks5://", "", "   ", "не-url"] {
            let config = EngineConfig {
                proxy: Some(bad.to_string()),
                ..base.clone()
            }
            .sanitized();
            assert!(config.proxy.is_none(), "прокси {bad:?} должен отключаться");
        }
        let socks = EngineConfig {
            proxy: Some(" socks5://user:pass@127.0.0.1:1080 ".to_string()),
            ..base.clone()
        }
        .sanitized();
        assert_eq!(
            socks.proxy.as_deref(),
            Some("socks5://user:pass@127.0.0.1:1080")
        );
        // https-схема тоже допустима: прокси шифрует только туннель.
        let https = EngineConfig {
            proxy: Some("https://proxy.local:8443".to_string()),
            ..base.clone()
        }
        .sanitized();
        assert_eq!(https.proxy.as_deref(), Some("https://proxy.local:8443"));
        // Отрицательный и NaN ratio — «без ограничения», время не трогаем.
        let negative = EngineConfig {
            seed_ratio_limit: -2.5,
            seed_time_limit_min: 10,
            ..base.clone()
        }
        .sanitized();
        assert_eq!(negative.seed_ratio_limit, 0.0);
        assert_eq!(negative.seed_time_limit_min, 10);
        let nan = EngineConfig {
            seed_ratio_limit: f64::NAN,
            ..base
        }
        .sanitized();
        assert_eq!(nan.seed_ratio_limit, 0.0);
    }

    #[test]
    fn states_serialize_lowercase() {
        let value = serde_json::to_string(&TorrentState::Downloading).unwrap();
        assert_eq!(value, "\"downloading\"");
        let value = serde_json::to_string(&TorrentState::Metadata).unwrap();
        assert_eq!(value, "\"metadata\"");
        let value = serde_json::to_string(&TorrentState::Checking).unwrap();
        assert_eq!(value, "\"checking\"");
    }

    #[test]
    fn priority_serializes_lowercase() {
        let value = serde_json::to_string(&FilePriority::High).unwrap();
        assert_eq!(value, "\"high\"");
        let value = serde_json::to_string(&FilePriority::Skip).unwrap();
        assert_eq!(value, "\"skip\"");
        assert_eq!(FilePriority::default(), FilePriority::Normal);
    }

    #[test]
    fn plan_respects_limits_and_user_pause() {
        let entries = vec![
            PlanEntry {
                id: 1,
                kind: PlanKind::Download,
                user_paused: false,
            },
            PlanEntry {
                id: 2,
                kind: PlanKind::Download,
                user_paused: false,
            },
            PlanEntry {
                id: 3,
                kind: PlanKind::Seed,
                user_paused: false,
            },
            PlanEntry {
                id: 4,
                kind: PlanKind::Seed,
                user_paused: false,
            },
            PlanEntry {
                id: 5,
                kind: PlanKind::Download,
                user_paused: true,
            },
            PlanEntry {
                id: 6,
                kind: PlanKind::Idle,
                user_paused: false,
            },
        ];
        // Без лимитов активны все, кроме выключенных и приостановленных вручную.
        assert_eq!(plan(&entries, (0, 0)), vec![1, 2, 3, 4]);
        // Слоты загрузки и раздачи считаются раздельно, порядок — по списку.
        assert_eq!(plan(&entries, (1, 1)), vec![1, 3]);
        assert_eq!(plan(&entries, (2, 1)), vec![1, 2, 3]);
        assert!(plan(&entries, (0, 0)).contains(&2));
        // Приостановленный вручную торрент не занимает слот даже при избытке.
        assert!(!plan(&entries, (5, 5)).contains(&5));
    }

    #[test]
    fn snapshot_serializes_snake_case() {
        let event = EngineEvent::StateChanged {
            id: 7,
            state: TorrentState::Seeding,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"kind\":\"state_changed\""), "{json}");
        assert!(json.contains("\"state\":\"seeding\""), "{json}");
    }

    #[test]
    fn rate_window_averages_and_forgets_old_samples() {
        let mut window = RateWindow::new(4);
        assert!(!window.filled());
        // Четыре отсчёта по 0,5 с и 1000 байт дают ровно 2000 байт/с.
        for _ in 0..4 {
            window.push(0.5, 1000);
        }
        assert!((window.rate() - 2000.0).abs() < 1e-6, "{}", window.rate());
        assert!(window.filled());
        // Пятый отсчёт с нулём вытесняет самый старый: 3000 байт за 2 с.
        window.push(0.5, 0);
        assert!((window.rate() - 1500.0).abs() < 1e-6, "{}", window.rate());
        // Полная остановка: окно заполняется нулями и честно показывает ноль.
        for _ in 0..4 {
            window.push(0.5, 0);
        }
        assert_eq!(window.rate(), 0.0);
        window.clear();
        assert_eq!(window.rate(), 0.0);
        assert!(!window.filled());
    }

    #[test]
    fn rate_window_ignores_bad_intervals() {
        // Нулевой интервал не должен давать деление на ноль (бесконечность).
        let mut window = RateWindow::new(4);
        window.push(0.0, 500);
        assert!(window.rate().is_finite(), "{}", window.rate());
    }

    #[test]
    fn eta_state_stays_stable_between_refreshes() {
        let stats = Stats::new("тест".to_string(), TorrentState::Downloading);
        store_f64(&stats.down_rate, 100_000.0);
        let first = stats.eta_estimate(10_000_000);
        assert!(first.is_some());
        // Второй вызов в пределах ETA_REFRESH обязан вернуть то же значение,
        // иначе цифра в UI дёргалась бы на каждом кадре.
        assert_eq!(stats.eta_estimate(10_000_000), first);
        // Остаток ноль — оценки нет (не «0 с»), и кэш сброшен.
        assert_eq!(stats.eta_estimate(0), None);
        // Вернувшаяся загрузка считается заново, а не отдаёт прошлую цифру.
        assert!(stats.eta_estimate(10_000_000).is_some());
    }

    #[test]
    fn eta_is_none_without_measurable_speed() {
        let stats = Stats::new("тест".to_string(), TorrentState::Downloading);
        assert_eq!(stats.eta_estimate(1_000_000), None);
        // Ниже порога ETA_MIN_RATE прогноз не строится.
        store_f64(&stats.down_rate, 100.0);
        assert_eq!(stats.eta_estimate(1_000_000), None);
    }

    #[test]
    fn unix_time_is_positive() {
        assert!(now_unix() > 1_600_000_000);
    }

    #[test]
    fn seed_ratio_counts_only_downloaded_bytes() {
        // Готовые данные: скачано 0, но отдано — коэффициент бесконечен,
        // иначе лимит раздачи не срабатывал бы никогда (D11).
        assert!(seed_ratio(5_000, 0).is_infinite());
        assert_eq!(seed_ratio(0, 0), 0.0);
        assert_eq!(seed_ratio(0, 1_000), 0.0);
        assert_eq!(seed_ratio(1_500, 1_000), 1.5);
        // Отдали меньше, чем скачали, — доля меньше единицы.
        assert!((seed_ratio(250, 1_000) - 0.25).abs() < 1e-9);
    }

    #[test]
    fn seed_limits_trigger_on_ratio_and_time() {
        let minute = Duration::from_secs(60);
        // Нулевые лимиты — без ограничений, даже при огромном соотношении.
        assert!(!seed_limit_hit(0.0, 0, 99.0, minute * 60));
        // Соотношение: строго по порогу, ниже порога раздаём дальше.
        assert!(seed_limit_hit(2.0, 0, 2.0, Duration::ZERO));
        assert!(!seed_limit_hit(2.0, 0, 1.99, Duration::ZERO));
        // Время: сравниваем с лимитом в минутах.
        assert!(seed_limit_hit(0.0, 30, 0.0, minute * 30));
        assert!(!seed_limit_hit(
            0.0,
            30,
            0.0,
            minute * 30 - Duration::from_secs(1)
        ));
        // Любой из двух сработавших лимитов достаточен.
        assert!(seed_limit_hit(1.0, 60, 1.0, Duration::ZERO));
    }

    #[test]
    fn seed_meter_stops_and_resets() {
        let meter = SeedMeter::default();
        assert!(!meter.limit_reached());
        assert_eq!(meter.elapsed(), Duration::ZERO);
        meter.note_seeding();
        // Повторная отметка не обнуляет уже накопленное время.
        meter.note_seeding();
        std::thread::sleep(Duration::from_millis(5));
        assert!(meter.elapsed() > Duration::ZERO);
        meter.mark_limit_reached();
        assert!(meter.limit_reached());
        // Остановка раздачи сбрасывает только счётчик времени, но не флаг.
        meter.note_stopped();
        assert_eq!(meter.elapsed(), Duration::ZERO);
        assert!(meter.limit_reached());
        // Ручное возобновление снимает флаг.
        meter.reset();
        assert!(!meter.limit_reached());
        assert_eq!(meter.elapsed(), Duration::ZERO);
    }

    #[test]
    fn schedule_window_bounds_and_crossing_midnight() {
        // Обычное окно: полуинтервал [from, to).
        assert!(schedule_window_active(600, 900, 600));
        assert!(schedule_window_active(600, 900, 899));
        assert!(!schedule_window_active(600, 900, 900));
        assert!(!schedule_window_active(600, 900, 599));
        // Окно через полночь: вечер и раннее утро.
        assert!(schedule_window_active(1380, 360, 1380));
        assert!(schedule_window_active(1380, 360, 1439));
        assert!(schedule_window_active(1380, 360, 0));
        assert!(schedule_window_active(1380, 360, 359));
        assert!(!schedule_window_active(1380, 360, 360));
        assert!(!schedule_window_active(1380, 360, 720));
        // Окно нулевой длины — расписание выключено.
        assert!(!schedule_window_active(0, 0, 0));
        assert!(!schedule_window_active(720, 720, 720));
        // Значения вне диапазона суток приводятся к нему.
        assert!(schedule_window_active(1440 + 60, 120, 61));
    }

    #[test]
    fn config_sanitizes_schedule() {
        let config = EngineConfig {
            sequential: true,
            schedule_enabled: true,
            schedule_from_min: 1440 + 90,
            schedule_to_min: 2000,
            schedule_download_limit_kib: 5_000_000,
            schedule_upload_limit_kib: 7,
            ..EngineConfig::default()
        }
        .sanitized();
        assert!(config.sequential);
        // Минуты приводятся к суткам, лимиты — к пределу.
        assert_eq!(config.schedule_from_min, 90);
        assert_eq!(config.schedule_to_min, 2000 % 1440);
        assert!(config.schedule_enabled);
        assert_eq!(config.schedule_download_limit_kib, MAX_SCHEDULE_LIMIT_KIB);
        assert_eq!(config.schedule_upload_limit_kib, 7);
        // Окно нулевой длины — расписание не работает и выключается.
        let zero = EngineConfig {
            schedule_enabled: true,
            schedule_from_min: 600,
            schedule_to_min: 600,
            ..EngineConfig::default()
        }
        .sanitized();
        assert!(!zero.schedule_enabled);
    }

    #[test]
    fn tracker_list_is_normalized() {
        let urls = vec![
            "  http://tracker.example/announce  ".to_string(),
            String::new(),
            "   ".to_string(),
            "HTTP://Tracker.Example/announce".to_string(),
            "udp://tracker.example:1337".to_string(),
        ];
        assert_eq!(
            normalize_trackers(urls).unwrap(),
            vec![
                "http://tracker.example/announce".to_string(),
                "udp://tracker.example:1337".to_string(),
            ]
        );
        // Пустой список разрешён: пиры ищутся через DHT и PEX.
        assert!(normalize_trackers(Vec::new()).unwrap().is_empty());
        // Неподдерживаемая схема и адрес без хоста — ошибка ввода.
        for bad in ["ftp://tracker.example/announce", "http://", "не-url"] {
            let err = normalize_trackers(vec![bad.to_string()]).unwrap_err();
            assert!(
                matches!(err, EngineError::InvalidInput(_)),
                "{bad:?}: {err:?}"
            );
        }
        // Список подрезается до предела, дубли при этом не появляются.
        let many: Vec<String> = (0..150)
            .map(|index| format!("http://t{index}.example/announce"))
            .collect();
        assert_eq!(normalize_trackers(many).unwrap().len(), MAX_TRACKERS);
    }

    #[tokio::test]
    async fn diagnostics_of_empty_manager() {
        let manager = TorrentManager::new(EngineConfig {
            dht: false,
            port_mapping: false,
            ..EngineConfig::default()
        });
        let diagnostics = manager.diagnostics();
        assert_eq!(diagnostics.torrents, 0);
        assert_eq!(diagnostics.active, 0);
        assert_eq!(diagnostics.peers, 0);
        assert_eq!(diagnostics.download_bps, 0);
        assert_eq!(diagnostics.upload_bps, 0);
        assert!(!diagnostics.dht);
        assert_eq!(diagnostics.dht_nodes, 0);
        assert!(!diagnostics.port_mapping);
        assert_eq!(diagnostics.mapped_external, None);
        assert!(!diagnostics.schedule_enabled);
        assert!(!diagnostics.schedule_active);
        assert_eq!(diagnostics.download_limit_kib, 0);
        assert_eq!(diagnostics.upload_limit_kib, 0);
        assert!(!diagnostics.sequential);
        // Менеджер только что создан — счётчик времени должен быть мал.
        assert!(diagnostics.uptime_secs < 60);
    }

    #[tokio::test]
    async fn info_hash_is_available_right_after_add() {
        let manager = TorrentManager::new(EngineConfig {
            dht: false,
            port_mapping: false,
            ..EngineConfig::default()
        });
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let id = manager
            .add_magnet(&format!("magnet:?xt=urn:btih:{hash}"), None)
            .await
            .expect("magnet должен добавиться");
        // Хеш раньше брали из `snapshot()`: снимок собирается асинхронно, и
        // сразу после добавления сессия записывала в файл пустую строку.
        assert_eq!(manager.info_hash(id).as_deref(), Some(hash));
        assert_eq!(manager.info_hash(id + 1), None);
    }

    #[tokio::test]
    async fn torrent_controls_report_missing_torrent() {
        let manager = TorrentManager::new(EngineConfig {
            dht: false,
            port_mapping: false,
            ..EngineConfig::default()
        });
        assert!(matches!(
            manager.set_sequential(42, true),
            Err(EngineError::NotFound(42))
        ));
        assert!(matches!(
            manager.trackers(42),
            Err(EngineError::NotFound(42))
        ));
        assert!(matches!(
            manager.set_trackers(42, Vec::new()),
            Err(EngineError::NotFound(42))
        ));
        assert!(matches!(
            manager.reannounce(42),
            Err(EngineError::NotFound(42))
        ));
    }

    #[test]
    fn config_defaults_and_limits_are_consistent() {
        let config = EngineConfig::default();
        assert_eq!(config.max_peers_per_torrent, 100);
        assert_eq!(config.global_max_connections, 400);
        assert_eq!(config.connection_speed, 10);
        assert_eq!(config.max_active_downloads, 5);
        assert_eq!(config.max_active_seeds, 5);

        // Верхняя граница пиров на торрент — 500, а не молчаливые 200.
        for (value, expected) in [(0, 1), (1, 1), (200, 200), (500, 500), (501, 500)] {
            let sanitized = EngineConfig {
                max_peers_per_torrent: value,
                ..EngineConfig::default()
            }
            .sanitized();
            assert_eq!(
                sanitized.max_peers_per_torrent, expected,
                "max_peers={value}"
            );
        }
        let sanitized = EngineConfig {
            global_max_connections: 0,
            connection_speed: 0,
            ..EngineConfig::default()
        }
        .sanitized();
        assert_eq!(sanitized.global_max_connections, 1);
        assert_eq!(sanitized.connection_speed, 1);
        let huge = EngineConfig {
            global_max_connections: usize::MAX,
            connection_speed: usize::MAX,
            ..EngineConfig::default()
        }
        .sanitized();
        assert_eq!(huge.global_max_connections, MAX_GLOBAL_CONNECTIONS);
        assert_eq!(huge.connection_speed, MAX_CONNECTION_SPEED);
    }

    #[test]
    fn shared_connection_budget_paces_and_caps_attempts() {
        let budget = SharedConnections::new();
        let start = Instant::now();
        assert!(!budget.try_begin_attempt_at(start, 1000, 10));
        let mut started = 0usize;
        // 30 секунд шагами по 10 мс: темп 10/с даёт не больше 300 попыток.
        for step in 1..=3000u64 {
            let now = start + Duration::from_millis(step * 10);
            if budget.try_begin_attempt_at(now, 1000, 10) {
                started += 1;
                budget.finish_attempt_failed();
            }
        }
        assert!(started <= 300, "за 30 с начато {started} попыток (>300)");
        assert!(started >= 295, "темп слишком низкий: {started} за 30 с");
        assert_eq!(budget.snapshot().attempts_total, started as u64);

        // Глобальный лимит: резервирование попытки занимает слот до регистрации,
        // а суммарно активных пиров и попыток больше лимита не бывает.
        let budget = SharedConnections::new();
        let t = start + Duration::from_secs(10);
        assert!(budget.try_begin_attempt_at(t, 2, 100));
        assert!(budget.try_begin_attempt_at(t, 2, 100));
        assert!(
            !budget.try_begin_attempt_at(t, 2, 100),
            "третий слот сверх лимита 2 недопустим"
        );
        assert!(budget.finish_attempt_as_peer(2));
        assert!(budget.finish_attempt_as_peer(2));
        assert_eq!(budget.snapshot().peers, 2);
        assert!(!budget.try_begin_attempt_at(t, 2, 100));
        budget.peer_closed();
        assert!(budget.try_begin_attempt_at(t + Duration::from_secs(1), 2, 100));
        budget.finish_attempt_failed();
        assert_eq!(budget.snapshot().attempts, 0);
        // Входящее соединение тоже упирается в общий лимит.
        assert!(!budget.try_register_incoming(1));
    }
    /// Минимальный однофайловый .torrent с одним куском на все данные.
    fn single_file_torrent_bytes(name: &str, data: &[u8]) -> Vec<u8> {
        use crate::bencode;
        use crate::bencode::Value;
        use sha1::{Digest, Sha1};

        let mut info = BTreeMap::new();
        info.insert(b"length".to_vec(), Value::Int(data.len() as i64));
        info.insert(b"name".to_vec(), Value::string(name));
        info.insert(
            b"piece length".to_vec(),
            Value::Int(data.len().max(1) as i64),
        );
        let digest = Sha1::digest(data);
        info.insert(b"pieces".to_vec(), Value::Bytes(digest.to_vec()));
        let mut outer = BTreeMap::new();
        outer.insert(b"info".to_vec(), Value::Dict(info));
        bencode::encode(&Value::Dict(outer))
    }

    #[tokio::test]
    async fn remove_delete_files_closes_handles_before_deleting() {
        let temp = tempfile::tempdir().expect("временный каталог");
        let download_dir = temp.path().join("downloads");
        let manager = TorrentManager::new(EngineConfig {
            download_dir: download_dir.clone(),
            listen_port: 0,
            dht: false,
            port_mapping: false,
            ..EngineConfig::default()
        });
        let data = vec![7u8; 128 * 1024];
        let bytes = single_file_torrent_bytes("payload.bin", &data);
        let id = manager
            .add_file(bytes, None)
            .await
            .expect("торрент добавляется");
        let path = download_dir.join("payload.bin");
        assert!(
            path.is_file(),
            "файл торрента должен существовать до удаления"
        );

        // Держим handle и runtime, как это делают фоновые задачи/сессии: даже
        // после drop_handle() Storage с дескрипторами остаётся живым.
        let handle = manager.find(id).expect("handle торрента");
        let runtime = handle.runtime_clone().expect("рантайм торрента");
        manager
            .remove(id, true)
            .await
            .expect("удаление торрента с данными");

        assert!(!path.exists(), "файл данных должен быть удалён");
        {
            let mut storage = lk(&runtime.storage);
            assert!(
                storage.paths().is_empty(),
                "перед удалением файлов дескрипторы Storage должны быть закрыты"
            );
            assert!(
                storage.read_at(0, 1).is_err(),
                "закрытое хранилище не должно читать удалённые данные"
            );
            assert!(
                storage.acquire_writes().is_err(),
                "поздняя задача не должна заново открывать удалённый файл"
            );
        }
        assert!(
            !path.exists(),
            "поздняя задача не должна пересоздавать удалённый файл"
        );
        drop(handle);
        drop(runtime);
        manager.shutdown().await;
    }
}
