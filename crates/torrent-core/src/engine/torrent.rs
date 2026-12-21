//! Рантайм одного торрента: циклы трекеров, кондуктор подключений,
//! сборка кусков и работа с диском.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

use sha1::{Digest, Sha1};

use super::peer;
use super::{
    effective_limit, lk, rd, wr, EngineConfig, EngineEvent, Flags, HttpClient, Limits, Selection,
    SharedConnections, Stats, TorrentHandle, TorrentState, ANNOUNCE_NUM_WANT, BLOCK_SIZE,
    REQUEST_WINDOW, REQUEST_WINDOW_MAX, REQUEST_WINDOW_MIN,
};
use crate::bitfield::Bitfield;
use crate::metainfo::{InfoHash, Metainfo};
use crate::picker::{PickOrder, PiecePicker, PieceStatus};
use crate::storage::Storage;
use crate::tracker::{self, AnnounceEvent, AnnounceRequest, PeerAddr};

/// Период кондуктора: как часто проверяем, нужны ли новые пиры.
const DRIVE_TICK: Duration = Duration::from_millis(400);
/// Базовая пауза перед повторным подключением к пиру, с которым сессия
/// закрылась или не открылась.
const RETRY_BASE: Duration = Duration::from_secs(5);
/// Максимальная пауза между попытками.
const RETRY_MAX: Duration = Duration::from_secs(300);
/// Как часто забираем из DHT найденных пиров.
const DHT_POLL: Duration = Duration::from_secs(30);
/// Как часто повторяем `announce_peer` в DHT.
const DHT_ANNOUNCE: Duration = Duration::from_secs(300);
/// Пауза цикла веб-сидов, когда качать нечего (нет нужных кусков или пауза).
const WEB_SEED_IDLE: Duration = Duration::from_secs(5);
/// Пауза после неудачной попытки, прежде чем пробовать следующий веб-сид.
const WEB_SEED_RETRY: Duration = Duration::from_secs(5);
/// Предельное время одной попытки скачать кусок с веб-сида.
const WEB_SEED_DEADLINE: Duration = Duration::from_secs(90);
/// Сколько новых соединений открываем за один такт кондуктора.
const CONNECT_BURST: usize = 32;
/// Сколько адресов держим в очереди на подключение.
///
/// Очередь — это буфер между «нашли пира» и «позвонили ему»; 256 адресов
/// покрывают глобальный темп 10/с на ~25 с и не копят тысячи мёртвых пиров.
const PENDING_LIMIT: usize = 256;
/// Предел множества адресов, уже предложенных трекером/пирами.
const SEEN_LIMIT: usize = 4096;
/// Предел множества всех когда-либо известных адресов.
const KNOWN_LIMIT: usize = 8192;
/// Сколько циклов объявлений держим на один торрент.
///
/// Трекеров в метаинфо бывает десятки, а объявляться всем сразу — это шквал
/// запросов на старте. Остальные адреса подхватываются, если список изменится.
const MAX_TRACKER_LOOPS: usize = 64;
/// Через сколько считаем запрошенный блок потерянным и просим заново.
///
/// Без этого таймаута «призрак» в `inflight` навсегда съедает место в окне
/// запросов (а `Cancel` от пира мы игнорируем), и соединение деградирует
/// до скорости одного блока за приём.
const BLOCK_TIMEOUT: Duration = Duration::from_secs(8);
/// Ожидаемая длина блока: 16 КиБ, у последнего блока куска — остаток до конца.
///
/// Протокол не разрешает присылать блок другой длины. Раньше короткий блок
/// засчитывался как принятый: кусок «собирался» и не сходился по SHA-1, а
/// виноватым оказывался честный пир (штраф, потом бан).
fn expected_block_len(piece_len: usize, begin: u32) -> usize {
    piece_len
        .saturating_sub(begin as usize)
        .min(BLOCK_SIZE as usize)
}
/// Сколько пиров одновременно держим разчокнутыми на отдачу.
///
/// По BEP 3 обе стороны стартуют «зачокнутыми», и пока мы не пришлём
/// `Unchoke`, пир не отдаёт нам ничего. Один-два разчокнутых пира дают
/// тит-фо-тат рейтинг на уровне новичка, и хорошие сиды нас игнорируют.
const UNCHOKE_SLOTS: usize = 8;
/// Слотов, которые всегда остаются под входящие подключения.
const INCOMING_RESERVE: usize = 8;
/// Как часто сид передаёт слово следующей группе пиров.
///
/// Тит-фо-тат по скорости скачивания для сида бессмыслен: у всех пиров
/// down_rate = 0, ранг вырождается в «кто раньше подключился», и отдача
/// залипает на первых восьми (D17). Сид обслуживает пиров круговым окном.
const SEED_ROTATE: Duration = Duration::from_secs(20);
/// Как часто пробуем нового пира «на удачу».
///
/// Раз в 30 секунд разчокиваем одного случайного пира вне топ-8: без этого
/// новый быстрый сид никогда не получит от нас данные, а его tit-for-tat так и
/// не разчокнет нас. По BEP 3 такой «оптимистичный разчок» и задуман.
pub(crate) const OPTIMISTIC_INTERVAL: Duration = Duration::from_secs(30);

/// Окружение, общее для всех сессий одного торрента (без ссылки на менеджер,
/// чтобы не образовывать цикл `Arc`).
#[derive(Clone)]
pub(crate) struct Env {
    pub(crate) peer_id: [u8; 20],
    /// HTTP-клиент сессии: общий слот, который переживает смену прокси.
    pub(crate) http: HttpClient,
    pub(crate) config: Arc<std::sync::RwLock<EngineConfig>>,
    pub(crate) port: u16,
    pub(crate) events: broadcast::Sender<EngineEvent>,
    pub(crate) shutdown: Arc<AtomicBool>,
    pub(crate) limits: Arc<std::sync::RwLock<Limits>>,
    /// Общие на сессию ведра лимитов скорости (одно на менеджер торрентов).
    pub(crate) shared: Arc<SharedLimiters>,
    /// Общий лимит соединений и token-bucket темпа подключений.
    pub(crate) connections: Arc<SharedConnections>,
    /// Общий исходящий UDP-сокет uTP для всех торрентов.
    pub(crate) utp_out: crate::utp::OutboundUtp,
    /// Узел DHT сессии: общий слот на все торренты, `None` — DHT выключен.
    pub(crate) dht: Arc<std::sync::RwLock<Option<Arc<crate::dht::Dht>>>>,
    /// Действующие глобальные лимиты с учётом расписания (общие на сессию).
    pub(crate) now: Arc<super::EffectiveLimits>,
}

/// Запрос блока у пира.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) index: u32,
    pub(crate) begin: u32,
    pub(crate) length: u32,
}

/// Собираемый кусок: один владелец, набор уже полученных блоков.
pub(crate) struct PieceBuffer {
    pub(crate) owner: u64,
    pub(crate) data: Vec<u8>,
    pub(crate) received: Vec<bool>,
    pub(crate) total_blocks: u32,
    pub(crate) got: u32,
    /// Запрошенные блоки и время запроса: без времени «призрак» в наборе
    /// занимал бы место в окне вечно (на `Cancel` от пира мы не реагируем).
    pub(crate) inflight: HashMap<u32, Instant>,
}

impl PieceBuffer {
    fn new(owner: u64, size: usize) -> PieceBuffer {
        let total_blocks = size.div_ceil(BLOCK_SIZE as usize) as u32;
        PieceBuffer {
            owner,
            data: vec![0u8; size],
            received: vec![false; total_blocks as usize],
            total_blocks,
            got: 0,
            inflight: HashMap::new(),
        }
    }
}

/// Состояние подключённого пира.
pub(crate) struct PeerRecord {
    pub(crate) addr: SocketAddr,
    pub(crate) client: String,
    pub(crate) have: Bitfield,
    pub(crate) am_choking: bool,
    pub(crate) am_interested: bool,
    pub(crate) peer_choking: bool,
    /// Пир сообщил, что заинтересован в нас, — отдельно от `am_choking`.
    pub(crate) peer_interested: bool,
    pub(crate) owned_piece: Option<u32>,
    /// Запрошенные блоки и время отправки запроса (для таймаута блока).
    pub(crate) inflight: HashMap<u32, Instant>,
    /// Сколько блоков держим «в полёте» у этого пира (растёт на быстрых
    /// соединениях, сжимается при потерях и таймаутах).
    pub(crate) window: usize,
    pub(crate) down_bytes: u64,
    pub(crate) up_bytes: u64,
    pub(crate) last_down: u64,
    pub(crate) last_up: u64,
    pub(crate) down_rate: f64,
    /// Запросы блоков, отложенные из-за пустого ведра отдачи (D10).
    pub(crate) pending_uploads: std::collections::VecDeque<(u32, u32, u32)>,
    pub(crate) up_rate: f64,
    pub(crate) sample_at: Instant,
}

impl PeerRecord {
    fn new(addr: SocketAddr, piece_count: usize) -> PeerRecord {
        PeerRecord {
            addr,
            client: "неизвестный".to_string(),
            have: Bitfield::new(piece_count),
            // По BEP 3 в начале мы обоих «душим», но раз мы не отдаём
            // кусков, пока не пришлём Unchoke, честнее сразу считать себя
            // разблокированным для отдачи — см. `should_unchoke`.
            am_choking: true,
            am_interested: false,
            peer_choking: true,
            peer_interested: false,
            owned_piece: None,
            inflight: HashMap::new(),
            window: REQUEST_WINDOW,
            down_bytes: 0,
            up_bytes: 0,
            last_down: 0,
            last_up: 0,
            down_rate: 0.0,
            pending_uploads: std::collections::VecDeque::new(),
            up_rate: 0.0,
            sample_at: Instant::now(),
        }
    }
}

/// Пауза перед повторной загрузкой куска, не прошедшего проверку SHA-1.
/// Выполняет синхронную работу с диском, не блокируя реактор.
///
/// Файлы читаются и пишутся обычным `std::fs` под мьютексом. В
/// многопоточном рантайме такая работа уходит в `block_in_place`: остальные
/// задачи (сеть, таймеры) продолжают идти, а не ждут диск.
fn disk<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::RuntimeFlavor;
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// Задержка перед повтором подключения после `attempts` неудач.
pub(crate) fn retry_delay(attempts: u32) -> Duration {
    let shift = attempts.min(6);
    let factor = 1u32 << shift;
    (RETRY_BASE * factor).min(RETRY_MAX)
}

pub(crate) struct PieceCooldown {
    pub(crate) until: Instant,
    pub(crate) strikes: u32,
}

/// Кусок, который веб-сид отдаёт по частям из-за лимита скорости.
struct PartialPiece {
    index: u32,
    /// Смещение куска в файле.
    offset: u64,
    /// Собранные байты: запись на диск и хэш — только когда кусок целиком.
    data: Vec<u8>,
    /// Сколько байт уже получено.
    filled: usize,
}

/// Пир, к которому нужно вернуться после неудачного или закрытого соединения.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryEntry {
    /// Когда можно пробовать снова.
    pub(crate) at: Instant,
}

/// Ограниченное множество адресов с вытеснением самых старых (FIFO).
///
/// Раньше при переполнении `HashSet` просто очищался целиком: дедупликация
/// «забывала всё», и старые адреса снова наполняли очередь подключений.
#[derive(Debug)]
pub(crate) struct BoundedAddrSet {
    set: HashSet<SocketAddr>,
    order: VecDeque<SocketAddr>,
    limit: usize,
}

impl BoundedAddrSet {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            set: HashSet::with_capacity(limit.min(1024)),
            order: VecDeque::with_capacity(limit.min(1024)),
            limit: limit.max(1),
        }
    }

    /// Вставляет адрес; `true` — адреса ещё не было.
    pub(crate) fn insert(&mut self, addr: SocketAddr) -> bool {
        if !self.set.insert(addr) {
            return false;
        }
        self.order.push_back(addr);
        while self.set.len() > self.limit {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }

    /// Удаляет адрес; `true` — он был в множестве.
    pub(crate) fn remove(&mut self, addr: &SocketAddr) -> bool {
        if !self.set.remove(addr) {
            return false;
        }
        // Порядок важен только для вытеснения; при удалении подчищаем его,
        // чтобы повторная вставка не воскресила старую запись.
        self.order.retain(|item| item != addr);
        true
    }

    pub(crate) fn len(&self) -> usize {
        self.set.len()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &SocketAddr> {
        self.order.iter()
    }
}

/// Планирует повторную попытку и возвращает назначенную задержку.
///
/// Счётчик попыток хранится отдельно от очереди `retry`: запись из очереди
/// удаляется при `promote_retries`, но серия неудач должна сохраняться до
/// успешной регистрации пира. Иначе мёртвый адрес долбился каждые 5 секунд.
fn schedule_retry_in(
    retry: &mut HashMap<SocketAddr, RetryEntry>,
    attempts: &mut HashMap<SocketAddr, u32>,
    addr: SocketAddr,
    now: Instant,
) -> RetryEntry {
    let count = attempts.get(&addr).copied().unwrap_or(0);
    let entry = RetryEntry {
        at: now + retry_delay(count),
    };
    if !attempts.contains_key(&addr) && attempts.len() >= KNOWN_LIMIT {
        // Долгая сессия с постоянно новыми мёртвыми адресами не должна
        // раздувать карту серий неудач бесконечно.
        if let Some(victim) = attempts.keys().next().copied() {
            attempts.remove(&victim);
        }
    }
    attempts.insert(addr, count.saturating_add(1));
    retry.insert(addr, entry);
    entry
}

/// Изменяемое состояние торрента под одним мьютексом.
pub(crate) struct RuntimeState {
    pub(crate) picker: PiecePicker,
    pub(crate) buffers: HashMap<u32, PieceBuffer>,
    pub(crate) peers: HashMap<u64, PeerRecord>,
    pub(crate) pending: VecDeque<SocketAddr>,
    /// Адреса, которые трекер предложил и мы ещё не отбросили как мёртвые.
    pub(crate) seen: BoundedAddrSet,
    /// Все адреса, когда-либо полученные от трекера. Не чистится при закрытии
    /// сессии: именно из него `requeue_peers` восстанавливает очередь после паузы.
    pub(crate) known: BoundedAddrSet,
    pub(crate) connecting: usize,
    /// Адреса, для которых сейчас идёт исходящая попытка подключения.
    ///
    /// Без этого набора слот кондуктора утекал: `run()` мог вернуть ошибку
    /// после успешного TCP-соединения (молчащий пир, чужой info-hash), и
    /// `connecting` уже никто не уменьшал. Через несколько десятков таких
    /// попыток торрент переставал подключаться вовсе.
    pub(crate) dialing: HashSet<SocketAddr>,
    /// Куски, отложенные после неудачной проверки хэша: индекс -> срок паузы.
    pub(crate) cooldown: HashMap<u32, PieceCooldown>,
    /// Адреса на повторное подключение с паузой (1.9).
    ///
    /// Раньше закрытая сессия забывалась до следующего объявления трекера:
    /// при интервале 30 минут отдача «затухала», а после перезапуска
    /// `requeue_peers` давал всплеск — ровно то, что замечал пользователь.
    pub(crate) retry: HashMap<SocketAddr, RetryEntry>,
    /// Серия неудачных попыток по адресу; сбрасывается только успешным `register`.
    pub(crate) retry_attempts: HashMap<SocketAddr, u32>,
    /// Адреса, забаненные за повторно испорченные куски (D15): до этого
    /// времени не подключаемся и не принимаем их в очередь.
    pub(crate) banned: HashMap<SocketAddr, Instant>,
    /// Кому сид раздаёт прямо сейчас (круговое окно, D17).
    pub(crate) seed_unchoked: Vec<u64>,
    /// С какого пира начинать следующее окно круговой раздачи.
    pub(crate) seed_cursor: usize,
    /// Когда окно раздачи последний раз сдвигалось.
    pub(crate) seed_turn_at: Instant,
    /// Сколько испорченных кусков пришло с адреса (бан после второго).
    pub(crate) bad_pieces: HashMap<SocketAddr, u32>,
    /// Пир, которому мы разчокиваем «на пробу» вопреки рейтингу.
    ///
    /// Без этого пир вне топ-8 никогда не получит от нас данные, а значит и сам
    /// не разчокнет нас: новый быстрый сид оставался бы задушенным навсегда.
    pub(crate) optimistic: Option<u64>,
    /// Когда оптимистичного пира выбирали в прошлый раз.
    pub(crate) optimistic_at: Instant,
    /// Состояние простого xorshift-генератора: выбор «на пробу» не должен
    /// каждый раз попадать в одного и того же пира.
    pub(crate) rng: u64,
}

/// Простейший ограничитель скорости по блокам/байтам.
pub(crate) struct RateLimiter {
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    fn new() -> RateLimiter {
        RateLimiter {
            tokens: 0.0,
            last: Instant::now(),
        }
    }

    fn refill(&mut self, per_second: f64, burst: f64) {
        let elapsed = self.last.elapsed().as_secs_f64();
        self.last = Instant::now();
        self.tokens = (self.tokens + per_second * elapsed).min(burst.max(1.0));
    }

    fn take(&mut self, amount: f64) -> bool {
        if self.tokens >= amount {
            self.tokens -= amount;
            true
        } else {
            false
        }
    }

    /// Сколько токенов доступно прямо сейчас; долив выполняется ровно один раз.
    fn available(&mut self, per_second: f64, burst: f64) -> f64 {
        self.refill(per_second, burst);
        self.tokens
    }
}

/// Ограничители скорости, общие на всю сессию (живут в `Inner` менеджера).
///
/// Ведро одно на сессию, поэтому при N торрентах глобальный лимит делится
/// между ними, а не умножается на N. Торрентный лимит проверяется сверх него.
pub(crate) struct SharedLimiters {
    pub(crate) down: Mutex<RateLimiter>,
    pub(crate) up: Mutex<RateLimiter>,
}

impl SharedLimiters {
    pub(crate) fn new() -> SharedLimiters {
        SharedLimiters {
            down: Mutex::new(RateLimiter::new()),
            up: Mutex::new(RateLimiter::new()),
        }
    }
}

/// Сколько блоков можно запросить с учётом общего и торрентного лимитов.
///
/// Сначала считается потолок торрента (действующая скорость = минимум из
/// глобальной и торрентной), затем из общего ведра сессии забирается не больше
/// доступного. Каждое ведро доливается один раз за вызов и списывается ровно на
/// выданное количество блоков, поэтому двойного списания нет.
fn grant_download(
    own: &Mutex<RateLimiter>,
    shared: &Mutex<RateLimiter>,
    global_kib: u32,
    local_kib: u32,
    want: usize,
) -> usize {
    if want == 0 || (global_kib == 0 && local_kib == 0) {
        return want;
    }
    let blocks_per_second =
        effective_limit(global_kib, local_kib) as f64 * 1024.0 / BLOCK_SIZE as f64;
    let mut own_limiter = lk(own);
    // 0 в торрентном лимите означает «без своего потолка»: тогда ограничивает
    // только общее ведро сессии.
    let allowed = if local_kib == 0 {
        want
    } else {
        own_limiter.available(blocks_per_second, 64.0).floor() as usize
    };
    let allowed = allowed.min(want);
    if allowed == 0 {
        return 0;
    }
    let granted = if global_kib == 0 {
        allowed
    } else {
        let global_blocks = global_kib as f64 * 1024.0 / BLOCK_SIZE as f64;
        let mut shared_limiter = lk(shared);
        let granted = (shared_limiter.available(global_blocks, 64.0).floor() as usize).min(allowed);
        if granted != 0 {
            shared_limiter.take(granted as f64);
        }
        granted
    };
    if granted == 0 {
        return 0;
    }
    if local_kib != 0 {
        own_limiter.take(granted as f64);
    }
    granted
}

/// Можно ли отдать `length` байт с учётом общего и торрентного лимитов отдачи.
fn grant_upload(
    own: &Mutex<RateLimiter>,
    shared: &Mutex<RateLimiter>,
    global_kib: u32,
    local_kib: u32,
    length: usize,
) -> bool {
    if length == 0 || (global_kib == 0 && local_kib == 0) {
        return true;
    }
    let length = length as f64;
    let effective = effective_limit(global_kib, local_kib) as f64 * 1024.0;
    let mut own_limiter = lk(own);
    if local_kib != 0 && own_limiter.available(effective, 512.0 * 1024.0) < length {
        return false;
    }
    if global_kib != 0 {
        let mut shared_limiter = lk(shared);
        let global_bytes = global_kib as f64 * 1024.0;
        if shared_limiter.available(global_bytes, 512.0 * 1024.0) < length {
            return false;
        }
        shared_limiter.take(length);
    }
    if local_kib != 0 {
        own_limiter.take(length);
    }
    true
}

/// Освобождает кусок, который качал пир.
///
/// Если в буфере уже есть принятые блоки, кусок не выбрасываем: оставляем его
/// ничейным (`owner = 0`), и его подхватит следующий пир (см. `next_requests`).
/// Иначе на каждом `Choke` мы теряли бы до целого куска скачанного.
fn release_piece(state: &mut RuntimeState, index: u32) {
    let keep = match state.buffers.get_mut(&index) {
        Some(buffer) => {
            buffer.owner = 0;
            buffer.inflight.clear();
            buffer.got > 0
        }
        None => false,
    };
    if keep {
        return;
    }
    state.buffers.remove(&index);
    state.picker.release(index as usize);
}

/// Круговое окно раздачи: `ids` — заинтересованные пиры в стабильном порядке.
///
/// Возвращает пиров текущего окна и курсор следующего: каждый круг окно
/// сдвигается на [`UNCHOKE_SLOTS`], поэтому за несколько кругов данные
/// получают все, а не только первые подключившиеся (D17).
fn seed_window(ids: &[u64], cursor: usize) -> (Vec<u64>, usize) {
    if ids.is_empty() {
        return (Vec::new(), 0);
    }
    let len = ids.len();
    let start = cursor % len;
    let mut window = Vec::with_capacity(UNCHOKE_SLOTS.min(len));
    for step in 0..UNCHOKE_SLOTS.min(len) {
        window.push(ids[(start + step) % len]);
    }
    let next = (start + UNCHOKE_SLOTS) % len;
    (window, next)
}

/// Пересчитывает окно раздачи, если торрент стал сидом или прошёл срок.
fn refresh_seed_window(state: &mut RuntimeState) {
    if !state.picker.is_complete() {
        state.seed_unchoked.clear();
        return;
    }
    if !state.seed_unchoked.is_empty() && state.seed_turn_at.elapsed() < SEED_ROTATE {
        return;
    }
    let mut interested: Vec<u64> = state
        .peers
        .iter()
        .filter(|(_, peer)| peer.peer_interested)
        .map(|(id, _)| *id)
        .collect();
    interested.sort_unstable();
    let (window, next) = seed_window(&interested, state.seed_cursor);
    state.seed_cursor = next;
    state.seed_unchoked = window;
    state.seed_turn_at = Instant::now();
}

/// Позиция пира в тит-фо-тат рейтинге (0 — лучший), либо `None`, если пир не
/// заинтересован в наших данных и разчокивать его незачем.
///
/// Считаем по текущей скорости отдачи нам, а не по накопленным байтам: иначе
/// новичок с быстрым каналом никогда не обгонит старожила со счётчиком.
fn unchoke_rank(state: &RuntimeState, id: u64) -> Option<usize> {
    let peer = state.peers.get(&id)?;
    if !peer.peer_interested {
        return None;
    }
    let mut rank = 0;
    for (other_id, other) in &state.peers {
        if !other.peer_interested {
            continue;
        }
        let better = other.down_rate > peer.down_rate
            || (other.down_rate == peer.down_rate && *other_id < id);
        if better {
            rank += 1;
        }
    }
    Some(rank)
}

/// Активный торрент: метаданные уже есть, идёт обмен с пирами.
pub(crate) struct Runtime {
    pub(crate) id: u64,
    pub(crate) meta: Metainfo,
    pub(crate) env: Env,
    pub(crate) storage: Mutex<Storage>,
    pub(crate) state: Mutex<RuntimeState>,
    pub(crate) stats: Arc<Stats>,
    pub(crate) flags: Arc<Flags>,
    /// Текущий выбор файлов: какие куски качаем и сколько это байт.
    selection: std::sync::RwLock<Selection>,
    pub(crate) have_tx: broadcast::Sender<u32>,
    next_peer: AtomicU64,
    down_limiter: Mutex<RateLimiter>,
    up_limiter: Mutex<RateLimiter>,
    completed_announced: AtomicBool,
    /// Просит циклы трекеров объявиться раньше интервала, когда состояние
    /// изменилось не по расписанию (например, завершение из-за смены выбора
    /// файлов). Флаг, а не `Notify`, чтобы побудка не терялась, пока цикл
    /// занят запросом к трекеру.
    announce_pending: AtomicBool,
    /// Адреса, для которых уже запущен цикл объявлений.
    announcing: Mutex<HashSet<String>>,
}

impl Runtime {
    pub(crate) fn new(
        id: u64,
        meta: Metainfo,
        storage: Storage,
        stats: Arc<Stats>,
        flags: Arc<Flags>,
        env: Env,
    ) -> Arc<Runtime> {
        let piece_count = meta.info.piece_count();
        let (have_tx, _) = broadcast::channel(512);
        Arc::new(Runtime {
            id,
            meta,
            env,
            storage: Mutex::new(storage),
            state: Mutex::new(RuntimeState {
                picker: PiecePicker::new(piece_count),
                buffers: HashMap::new(),
                peers: HashMap::new(),
                pending: VecDeque::new(),
                seen: BoundedAddrSet::new(SEEN_LIMIT),
                known: BoundedAddrSet::new(KNOWN_LIMIT),
                connecting: 0,
                dialing: HashSet::new(),
                cooldown: HashMap::new(),
                retry: HashMap::new(),
                retry_attempts: HashMap::new(),
                banned: HashMap::new(),
                bad_pieces: HashMap::new(),
                seed_unchoked: Vec::new(),
                seed_cursor: 0,
                seed_turn_at: Instant::now(),
                optimistic: None,
                optimistic_at: Instant::now(),
                rng: {
                    // Начальное зерно: время старта плюс адрес торрента не нужен,
                    // достаточно разного старта у разных торрентов.
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|elapsed| elapsed.as_nanos() as u64)
                        .unwrap_or(0x9E37_79B9_7F4A_7C15);
                    nanos ^ (piece_count as u64).wrapping_mul(0x2545_F491_4F6C_DD1D) | 1
                },
            }),
            stats,
            flags,
            selection: std::sync::RwLock::new(Selection::empty()),
            have_tx,
            next_peer: AtomicU64::new(1),
            down_limiter: Mutex::new(RateLimiter::new()),
            up_limiter: Mutex::new(RateLimiter::new()),
            completed_announced: AtomicBool::new(false),
            announce_pending: AtomicBool::new(false),
            announcing: Mutex::new(HashSet::new()),
        })
    }

    /// Запускает фоновые задачи торрента (трекеры + кондуктор).
    pub(crate) fn start(self: &Arc<Self>) {
        // Трекеры из метаинфо — в своём порядке; добавленные вручную (например,
        // для magnet) идут следом и не теряются при появлении метаданных.
        let mut trackers = self.meta.trackers();
        for url in rd(&self.stats.trackers).clone() {
            if !trackers.contains(&url) {
                trackers.push(url);
            }
        }
        self.stats.set_trackers(trackers);
        self.spawn_tracker_loops();
        let runtime = self.clone();
        tokio::spawn(async move { runtime.drive_loop().await });
        // DHT — отдельный цикл: опрос найденных пиров и анонс раздаваемого порта.
        let runtime = self.clone();
        tokio::spawn(async move { runtime.dht_loop().await });
        // Веб-сиды нужны только если в метаинфо они вообще объявлены.
        if !self.meta.url_list.is_empty() {
            let runtime = self.clone();
            tokio::spawn(async move { runtime.web_seed_loop().await });
        }
    }

    pub(crate) fn stopping(&self) -> bool {
        self.flags.removed() || self.env.shutdown.load(Ordering::Relaxed)
    }

    pub(crate) fn have_bitfield(&self) -> Bitfield {
        lk(&self.state).picker.have().clone()
    }

    pub(crate) fn is_complete(&self) -> bool {
        lk(&self.state).picker.is_complete()
    }

    /// Закрывает файлы на запись, оставляя их читаемыми для других программ.
    ///
    /// Windows не даёт запустить `.exe` и открыть файл, пока на нём висит
    /// дескриптор с правом записи, поэтому завершённые, приостановленные и
    /// стоящие в очереди торренты держат файлы только для чтения.
    pub(crate) fn release_writes(&self) -> Result<(), String> {
        let mut storage = lk(&self.storage);
        storage
            .release_writes()
            .map_err(|err| format!("не удалось освободить файлы: {err}"))
    }

    /// Снова открывает файлы на запись: торрент продолжает загрузку.
    pub(crate) fn acquire_writes(&self) -> Result<(), String> {
        let mut storage = lk(&self.storage);
        storage
            .acquire_writes()
            .map_err(|err| format!("не удалось открыть файлы для записи: {err}"))
    }

    /// Перепроверяет все куски на диске по SHA-1 и восстанавливает битовую карту.
    ///
    /// Вызывается ручной перепроверкой (`TorrentManager::recheck`): на время
    /// работы обмен с пирами остановлен, прогресс растёт в `pieces_have`, а по
    /// завершении состояние приводится в соответствие с тем, что реально
    /// лежит на диске.
    pub(crate) async fn verify_all(self: &Arc<Self>) {
        let piece_count = self.meta.info.piece_count();
        // Обмен остановлен, поэтому очереди запросов и недоделанные буферы
        // можно выбросить целиком: после проверки они всё равно не нужны.
        {
            let mut state = lk(&self.state);
            state.buffers.clear();
            state.pending.clear();
            state.cooldown.clear();
            for peer in state.peers.values_mut() {
                peer.owned_piece = None;
                peer.inflight.clear();
            }
            state.picker.reset_have();
        }
        self.stats.pieces_have.store(0, Ordering::Relaxed);
        self.stats.have_bytes.store(0, Ordering::Relaxed);
        let mut good_bytes = 0u64;
        for index in 0..piece_count {
            if self.stopping() {
                // Движок останавливается или торрент удаляют — прерываемся.
                return;
            }
            let size = self.meta.info.piece_size(index) as usize;
            let offset = self.meta.info.piece_offset(index);
            let read = disk(|| {
                let storage = lk(&self.storage);
                storage.read_at(offset, size)
            });
            let valid = match read {
                // Длина должна совпасть: недлинное чтение означает дыру в файлах.
                Ok(data) if data.len() == size => {
                    let expected = self.meta.info.pieces[index];
                    let mut hasher = Sha1::new();
                    hasher.update(&data);
                    hasher.finalize().as_slice() == expected.as_bytes().as_slice()
                }
                // Файла или куска на диске нет — данных нет.
                _ => false,
            };
            if valid {
                good_bytes += size as u64;
                lk(&self.state).picker.mark_have(index);
                self.stats.pieces_have.fetch_add(1, Ordering::Relaxed);
                let _ = self.have_tx.send(index as u32);
            }
            // Уступаем поток другим задачам: проверка большого торрента не
            // должна держать рантайм на несколько секунд.
            tokio::task::yield_now().await;
        }
        // Байт «на диске» — сумма проверенных кусков: это правда, а не сессия.
        self.stats.have_bytes.store(good_bytes, Ordering::Relaxed);
        let complete = self.is_complete();
        if !complete {
            // Торрент снова стал недокачанным (расширили выбор файлов или
            // проверка нашла пропуски): после следующего завершения трекер
            // должен снова получить event=completed.
            self.completed_announced.store(false, Ordering::Relaxed);
        }
        let seed = rd(&self.env.config).seed_after_complete;
        let mut next = match (complete, seed) {
            (true, true) => TorrentState::Seeding,
            (true, false) => TorrentState::Completed,
            (false, _) => TorrentState::Downloading,
        };
        // Пользовательская пауза сильнее результата проверки: торрент так и
        // остаётся на паузе, пока его не снимут с неё.
        if self.flags.user_paused() {
            next = TorrentState::Paused;
        }
        if next == TorrentState::Downloading {
            if let Err(message) = self.acquire_writes() {
                let _ = self.env.events.send(EngineEvent::Error {
                    id: self.id,
                    message,
                });
            }
        } else if let Err(message) = self.release_writes() {
            let _ = self.env.events.send(EngineEvent::Error {
                id: self.id,
                message,
            });
        }
        *lk(&self.stats.state) = next;
        let _ = self.env.events.send(EngineEvent::StateChanged {
            id: self.id,
            state: next,
        });
        if complete {
            // Трекеру мог понадобиться `event=completed` — сообщаем сразу.
            self.wake_announcer();
        }
    }

    /// Применяет карту проверенных кусков без чтения диска.
    ///
    /// Вызывается только из [`TorrentHandle::apply_resume`], когда вызывающая
    /// сторона сверила файлы на диске с сохранёнными отпечатками (размер и
    /// mtime). В отличие от [`Self::verify_all`] ничего не хэширует: карта
    /// считается верной, поэтому состояние выставляется сразу.
    pub(crate) fn apply_have(&self, have: &Bitfield, meta: &Metainfo) -> Result<(), String> {
        let piece_count = meta.info.piece_count();
        let mut have_bytes = 0u64;
        let mut count = 0u32;
        {
            let mut state = lk(&self.state);
            // Недоделанные куски и запросы не имеют смысла: карта заменяет их
            // целиком, а обмена с пирами в этот момент ещё нет.
            state.buffers.clear();
            state.pending.clear();
            state.cooldown.clear();
            for peer in state.peers.values_mut() {
                peer.owned_piece = None;
                peer.inflight.clear();
            }
            state.picker.reset_have();
            for index in 0..piece_count {
                if !have.get(index) {
                    continue;
                }
                state.picker.mark_have(index);
                have_bytes += meta.info.piece_size(index) as u64;
                count += 1;
            }
        }
        self.stats.pieces_have.store(count, Ordering::Relaxed);
        self.stats.have_bytes.store(have_bytes, Ordering::Relaxed);

        let complete = self.is_complete();
        if !complete {
            // Торрент снова стал недокачанным (расширили выбор файлов или
            // проверка нашла пропуски): после следующего завершения трекер
            // должен снова получить event=completed.
            self.completed_announced.store(false, Ordering::Relaxed);
        }
        let seed = rd(&self.env.config).seed_after_complete;
        let mut next = match (complete, seed) {
            (true, true) => TorrentState::Seeding,
            (true, false) => TorrentState::Completed,
            (false, _) => TorrentState::Downloading,
        };
        // Пауза пользователя сильнее результата: он сам решил не качать.
        if self.flags.user_paused() {
            next = TorrentState::Paused;
        }
        if next == TorrentState::Downloading {
            if let Err(message) = self.acquire_writes() {
                let _ = self.env.events.send(EngineEvent::Error {
                    id: self.id,
                    message,
                });
            }
        } else if let Err(message) = self.release_writes() {
            let _ = self.env.events.send(EngineEvent::Error {
                id: self.id,
                message,
            });
        }
        *lk(&self.stats.state) = next;
        let _ = self.env.events.send(EngineEvent::StateChanged {
            id: self.id,
            state: next,
        });
        if complete {
            self.wake_announcer();
        }
        Ok(())
    }
    /// Будит циклы объявлений, не теряя побудку.
    ///
    /// Одного `notify_waiters()` мало: он не оставляет permit, поэтому побудка
    /// пропадает, если цикл в этот момент не ждёт (например, ответ трекера ещё
    /// в пути) — и `event=completed` уходил бы только через интервал. Флаг
    /// переживает такую гонку.
    pub(crate) fn wake_announcer(&self) {
        self.announce_pending.store(true, Ordering::Relaxed);
    }

    /// Запускает циклы объявлений для адресов, у которых их ещё нет.
    ///
    /// Цикл на каждый адрес: у трекеров свои интервалы, и один медленный трекер
    /// не должен задерживать остальные. Сверх [`MAX_TRACKER_LOOPS`] адреса не
    /// запускаются.
    pub(crate) fn spawn_tracker_loops(self: &Arc<Self>) {
        let trackers = rd(&self.stats.trackers).clone();
        let mut announcing = lk(&self.announcing);
        for url in trackers {
            if announcing.len() >= MAX_TRACKER_LOOPS {
                break;
            }
            if !announcing.insert(url.clone()) {
                continue;
            }
            let runtime = self.clone();
            tokio::spawn(async move { runtime.tracker_loop(url).await });
        }
    }

    /// Применяет новый список трекеров: добирает циклы и объявляется сразу.
    pub(crate) fn refresh_trackers(self: &Arc<Self>) {
        self.spawn_tracker_loops();
        self.wake_announcer();
    }

    /// Переключает порядок выбора кусков.
    pub(crate) fn set_sequential(&self, on: bool) {
        lk(&self.state).picker.set_order(if on {
            PickOrder::Sequential
        } else {
            PickOrder::Rarest
        });
    }

    pub(crate) fn max_peers(&self) -> usize {
        rd(&self.env.config)
            .max_peers_per_torrent
            .clamp(1, super::MAX_PEERS_PER_TORRENT)
    }

    /// Сколько пиров можно набрать исходящими подключениями.
    ///
    /// Часть лимита держим под входящие: иначе исчерпанный лимит превращает
    /// нас в «глухого» личера, которому трекер предлагает пиров, а мы
    /// отвечаем отказом (D28).
    fn dial_limit(&self) -> usize {
        self.max_peers()
            .saturating_sub((self.max_peers() / 10).max(INCOMING_RESERVE))
            .max(1)
    }

    // -- подключения --------------------------------------------------------

    /// Кладёт адреса пиров в очередь подключения.
    pub(crate) fn add_candidates(&self, peers: Vec<PeerAddr>) {
        let mut state = lk(&self.state);
        for peer in peers {
            if peer.port == 0 || peer.ip.is_unspecified() {
                continue;
            }
            let addr = SocketAddr::new(peer.ip, peer.port);
            let now = Instant::now();
            // Забаненный адрес не возвращаем в очередь, пока бан не истёк.
            if state.banned.get(&addr).is_some_and(|until| *until > now) {
                continue;
            }
            // Адрес на паузе после неудачной попытки не возвращаем в очередь
            // раньше срока backoff: трекер может повторять его каждый анонс.
            if state.retry.get(&addr).is_some_and(|entry| entry.at > now) {
                continue;
            }
            // BoundedAddrSet вытесняет самые старые адреса, а не очищает всё:
            // дедупликация не «забывает» известных пиров при переполнении.
            state.known.insert(addr);
            if state.seen.insert(addr) {
                state.pending.push_back(addr);
            }
        }
        // Выбрасываем хвост, а не голову: на популярном торренте трекер отдаёт
        // свежие адреса последними (и ими же отвечают повторные объявления), а
        // старые в очереди — это те, до которых за минуты так и не дошло.
        while state.pending.len() > PENDING_LIMIT {
            if let Some(dropped) = state.pending.pop_back() {
                // Вытесненный хвост не считаем «уже виденным»: иначе повторный
                // анонс трекера никогда не смог бы вернуть его в очередь.
                state.seen.remove(&dropped);
            }
        }
    }

    /// Адреса, которые можно предложить пиру по PEX (BEP 11).
    ///
    /// Сначала идут подключённые пиры — они заведомо живые, затем остальные
    /// известные адреса. Адрес самого получателя не предлагается.
    pub(crate) fn pex_candidates(&self, exclude: SocketAddr, limit: usize) -> Vec<SocketAddr> {
        let state = lk(&self.state);
        let mut out: Vec<SocketAddr> = Vec::new();
        for peer in state.peers.values() {
            if peer.addr != exclude && !out.contains(&peer.addr) {
                out.push(peer.addr);
            }
        }
        for addr in state.known.iter() {
            if out.len() >= limit {
                break;
            }
            if *addr != exclude && !out.contains(addr) {
                out.push(*addr);
            }
        }
        out.truncate(limit);
        out
    }

    /// Пауза перед повтором подключения: экспоненциальная, но не больше
    /// [`RETRY_MAX`], чтобы мёртвый адрес не долбился каждые 400 мс.
    fn schedule_retry(&self, addr: SocketAddr) {
        let mut state = lk(&self.state);
        let now = Instant::now();
        let RuntimeState {
            retry,
            retry_attempts,
            ..
        } = &mut *state;
        schedule_retry_in(retry, retry_attempts, addr, now);
    }

    /// Возвращает в очередь адреса, у которых истекла пауза.
    ///
    /// Серия неудач (`retry_attempts`) при этом не сбрасывается: она живёт до
    /// успешной регистрации пира в `register`.
    pub(crate) fn promote_retries(&self) {
        let mut state = lk(&self.state);
        let now = Instant::now();
        state.banned.retain(|_, until| *until > now);
        let due: Vec<SocketAddr> = state
            .retry
            .iter()
            .filter(|(_, entry)| entry.at <= now)
            .map(|(addr, _)| *addr)
            .collect();
        for addr in due {
            state.retry.remove(&addr);
            let active = state.peers.values().any(|peer| peer.addr == addr);
            let banned = state.banned.contains_key(&addr);
            if !active
                && !banned
                && !state.pending.contains(&addr)
                && state.pending.len() < PENDING_LIMIT
            {
                // В начало очереди: именно этот пир недавно был жив и может
                // снова отдавать или принимать данные.
                state.known.insert(addr);
                state.seen.insert(addr);
                state.pending.push_front(addr);
            }
        }
    }

    /// Берёт следующего кандидата для попытки подключения.
    ///
    /// Слот и токен глобального темпа резервируются здесь же: пока лимит
    /// соединений или темп исчерпаны, адрес остаётся в очереди.
    pub(crate) fn take_candidate(&self) -> Option<SocketAddr> {
        let (max_connections, speed) = {
            let config = rd(&self.env.config);
            (config.global_max_connections, config.connection_speed)
        };
        let mut state = lk(&self.state);
        if state.pending.is_empty() {
            return None;
        }
        if !self
            .env
            .connections
            .try_begin_attempt(max_connections, speed)
        {
            return None;
        }
        let addr = state.pending.pop_front()?;
        state.dialing.insert(addr);
        state.connecting += 1;
        Some(addr)
    }

    /// Закрывает попытку подключения и освобождает слот кондуктора.
    ///
    /// Возвращает `true`, если попытка не дошла до регистрации пира: тогда
    /// адрес возвращается в оборот с паузой (трекер вправе предложить его
    /// снова, если пир ещё жив). Идемпотентна: повторный вызов для уже
    /// зарегистрированного адреса ничего не делает.
    pub(crate) fn dial_finished(&self, addr: SocketAddr) -> bool {
        let released = {
            let mut state = lk(&self.state);
            if state.dialing.remove(&addr) {
                state.connecting = state.connecting.saturating_sub(1);
                state.seen.remove(&addr);
                true
            } else {
                false
            }
        };
        if !released {
            return false;
        }
        self.env.connections.finish_attempt_failed();
        self.schedule_retry(addr);
        true
    }

    /// Снимает неудачное соединение со счётчика и возвращает адрес в оборот.
    pub(crate) fn candidate_failed(&self, addr: SocketAddr) {
        self.dial_finished(addr);
    }

    /// Возвращает в очередь подключения известные адреса, с которыми сейчас
    /// нет соединения. Нужно после паузы: сессии закрылись, а новых
    /// объявлений трекера пришлось бы ждать десятки секунд.
    pub(crate) fn requeue_peers(&self) {
        let mut state = lk(&self.state);
        let active: HashSet<SocketAddr> = state.peers.values().map(|peer| peer.addr).collect();
        // Источник — `known`, а не `seen`: `unregister` вычищает `seen`, и после
        // паузы он пуст, хотя адреса пиров мы уже знаем.
        let idle: Vec<SocketAddr> = state
            .known
            .iter()
            .copied()
            .filter(|addr| {
                !active.contains(addr)
                    && !state.dialing.contains(addr)
                    && !state
                        .banned
                        .get(addr)
                        .is_some_and(|until| *until > Instant::now())
            })
            .collect();
        // Ограничиваем пачку и проверяем дубли через множество: при 8192
        // известных адресах `contains` на каждый цикл давал O(n²) (D29).
        let mut queued: HashSet<SocketAddr> = state.pending.iter().copied().collect();
        for addr in idle.into_iter().take(PENDING_LIMIT) {
            if state.pending.len() >= PENDING_LIMIT {
                break;
            }
            if queued.insert(addr) {
                state.seen.insert(addr);
                state.pending.push_front(addr);
            }
        }
    }

    /// Регистрирует пира (исходящего или входящего) с учётом обоих лимитов.
    pub(crate) fn register(&self, addr: SocketAddr) -> Option<u64> {
        let (max, global_max) = {
            let config = rd(&self.env.config);
            (self.max_peers(), config.global_max_connections)
        };
        let mut state = lk(&self.state);
        // Слот кондуктора занимал только исходящий диалог: для входящего
        // соединения уменьшать счётчик нельзя.
        let was_dialing = state.dialing.remove(&addr);
        if was_dialing {
            state.connecting = state.connecting.saturating_sub(1);
        }
        // Глобальный лимит: резервирование попытки превращается в пира либо
        // освобождается; входящее соединение занимает свободный слот.
        let global_ok = if was_dialing {
            self.env.connections.finish_attempt_as_peer(global_max)
        } else {
            self.env.connections.try_register_incoming(global_max)
        };
        if !global_ok {
            if was_dialing {
                state.seen.remove(&addr);
                drop(state);
                self.schedule_retry(addr);
            }
            return None;
        }
        // Один адрес — одна сессия: иначе трекер/входящее соединение создают
        // дубль и два слота уходят впустую (D23).
        if state.peers.values().any(|peer| peer.addr == addr) {
            self.env.connections.peer_closed();
            state.seen.remove(&addr);
            return None;
        }
        if state.peers.len() >= max {
            // Мест нет — адрес не «сжигаем», а возвращаем в очередь. Иначе пир,
            // которому просто не хватило слота, пропадает до конца сессии: он
            // уже в `seen`, повторно трекер его не добавит, а соединения нет.
            self.env.connections.peer_closed();
            state.seen.remove(&addr);
            if state.pending.len() < PENDING_LIMIT && !state.pending.contains(&addr) {
                state.pending.push_front(addr);
            }
            return None;
        }
        let id = self.next_peer.fetch_add(1, Ordering::Relaxed);
        let peer = PeerRecord::new(addr, self.meta.info.piece_count());
        state.peers.insert(id, peer);
        // Успешная регистрация — единственная точка сброса серии неудач.
        state.retry.remove(&addr);
        state.retry_attempts.remove(&addr);
        Some(id)
    }

    pub(crate) fn unregister(&self, id: u64) {
        let mut state = lk(&self.state);
        if let Some(peer) = state.peers.remove(&id) {
            self.env.connections.peer_closed();
            state.picker.remove_peer(&peer.have);
            // Адрес снова доступен для подключения: сессия закрылась штатно
            // (пауза, смена торрента), и трекер может предложить его повторно.
            state.seen.remove(&peer.addr);
            let addr = peer.addr;
            drop(state);
            self.schedule_retry(addr);
            let mut state = lk(&self.state);
            if let Some(index) = peer.owned_piece {
                release_piece(&mut state, index);
            }
        }
    }

    /// Длина очереди кандидатов (для диагностики).
    pub(crate) fn pending_len(&self) -> usize {
        lk(&self.state).pending.len()
    }

    pub(crate) fn set_client(&self, id: u64, client: String) {
        if let Some(peer) = lk(&self.state).peers.get_mut(&id) {
            peer.client = client;
        }
    }

    // -- приём данных -------------------------------------------------------

    pub(crate) fn on_bitfield(&self, id: u64, have: Bitfield) {
        let mut state = lk(&self.state);
        let previous = match state.peers.get(&id) {
            Some(peer) => peer.have.clone(),
            None => return,
        };
        if previous.count() > 0 {
            state.picker.remove_peer(&previous);
        }
        state.picker.add_peer(&have);
        if let Some(peer) = state.peers.get_mut(&id) {
            peer.have = have;
        }
    }

    pub(crate) fn on_have(&self, id: u64, index: u32) {
        let mut state = lk(&self.state);
        if index as usize >= self.meta.info.piece_count() {
            return;
        }
        match state
            .peers
            .get(&id)
            .map(|peer| peer.have.get(index as usize))
        {
            Some(false) => {}
            _ => return,
        }
        if let Some(peer) = state.peers.get_mut(&id) {
            peer.have.set(index as usize);
        }
        state.picker.add_have(index as usize);
    }

    pub(crate) fn set_peer_choking(&self, id: u64, choking: bool) {
        let mut state = lk(&self.state);
        let owned = match state.peers.get(&id) {
            Some(peer) => peer.owned_piece,
            None => return,
        };
        if let Some(peer) = state.peers.get_mut(&id) {
            peer.peer_choking = choking;
            if choking {
                peer.owned_piece = None;
                peer.inflight.clear();
            }
        }
        // По BEP 3 после Unchoke пир обязан повторить запросы заново, поэтому
        // недокачанный кусок не выбрасываем: уже принятые блоки остаются в
        // буфере, а сам кусок подхватит следующий пир (см. `next_requests`).
        if choking {
            if let Some(index) = owned {
                release_piece(&mut state, index);
            }
        }
    }

    pub(crate) fn set_peer_interested(&self, id: u64, interested: bool) {
        if let Some(peer) = lk(&self.state).peers.get_mut(&id) {
            peer.peer_interested = interested;
        }
    }

    /// Ставит или снимает флаг «мы заинтересованы в пире».
    pub(crate) fn set_am_interested(&self, id: u64, value: bool) {
        if let Some(peer) = lk(&self.state).peers.get_mut(&id) {
            peer.am_interested = value;
        }
    }

    /// Сколько блоков ещё можно запросить у пира прямо сейчас.
    ///
    /// Заодно снимает просроченные запросы: `Cancel` от пира мы не
    /// обрабатываем, и без таймаута «призрак» потерянного блока занимал бы
    /// место в окне вечно, а пир тихо простаивал бы с пустым конвейером.
    pub(crate) fn peer_window(&self, id: u64) -> usize {
        let mut state = lk(&self.state);
        let now = Instant::now();
        let (window, busy, owned, stale) = {
            let Some(peer) = state.peers.get_mut(&id) else {
                return 0;
            };
            let stale: Vec<u32> = peer
                .inflight
                .iter()
                .filter(|(_, at)| now.duration_since(**at) >= BLOCK_TIMEOUT)
                .map(|(begin, _)| *begin)
                .collect();
            for begin in &stale {
                peer.inflight.remove(begin);
            }
            if !stale.is_empty() {
                // Блоки не пришли за `BLOCK_TIMEOUT` — канал узкий или пир
                // молчит: сжимаем окно, чтобы не заваливать его запросами.
                peer.window = (peer.window / 2).max(REQUEST_WINDOW_MIN);
            }
            (peer.window, peer.inflight.len(), peer.owned_piece, stale)
        };
        if let Some(index) = owned {
            if let Some(buffer) = state.buffers.get_mut(&index) {
                for begin in &stale {
                    buffer.inflight.remove(&(begin / BLOCK_SIZE));
                }
            }
        }
        window.saturating_sub(busy)
    }

    /// Пора ли отдавать пиру несжатый поток: он заинтересован, мы его душим и
    /// он входит в число лучших по отдаче нам.
    pub(crate) fn should_unchoke(&self, id: u64) -> bool {
        let mut state = lk(&self.state);
        let Some(peer) = state.peers.get(&id) else {
            return false;
        };
        if !peer.am_choking || !peer.peer_interested {
            return false;
        }
        if state.optimistic == Some(id) {
            return true;
        }
        refresh_seed_window(&mut state);
        if state.picker.is_complete() {
            // Сид: круговое окно вместо тит-фо-тата (D17).
            return state.seed_unchoked.contains(&id);
        }
        matches!(unchoke_rank(&state, id), Some(rank) if rank < UNCHOKE_SLOTS)
    }

    /// Пора ли задушить пира: интерес потерян, либо он вылетел из числа лучших.
    pub(crate) fn should_choke(&self, id: u64) -> bool {
        let mut state = lk(&self.state);
        let Some(peer) = state.peers.get(&id) else {
            return false;
        };
        if peer.am_choking {
            return false;
        }
        if !peer.peer_interested {
            return true;
        }
        refresh_seed_window(&mut state);
        if state.picker.is_complete() {
            return state.optimistic != Some(id) && !state.seed_unchoked.contains(&id);
        }
        state.optimistic != Some(id)
            && matches!(unchoke_rank(&state, id), Some(rank) if rank >= UNCHOKE_SLOTS)
    }

    /// Перевыбирает «пробного» пира раз в [`OPTIMISTIC_INTERVAL`].
    ///
    /// Вызывается тикером торрента (500 мс). Генератор свой, на xorshift:
    /// выбор меняется от раза к разу, а зависимости от `rand` у крейта нет.
    pub(crate) fn tick_optimistic(&self) {
        let mut state = lk(&self.state);
        // Окно раздачи двигается по своему таймеру, независимо от «пробного»
        // слота: тикер торрента зовёт нас каждые 500 мс.
        refresh_seed_window(&mut state);
        if state.optimistic_at.elapsed() < OPTIMISTIC_INTERVAL {
            return;
        }
        state.optimistic_at = Instant::now();
        let mut value = state.rng | 1;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        state.rng = value;
        let candidates: Vec<u64> = state
            .peers
            .iter()
            .filter(|(_, peer)| peer.peer_interested && peer.am_choking)
            .map(|(id, _)| *id)
            .filter(|id| matches!(unchoke_rank(&state, *id), Some(rank) if rank >= UNCHOKE_SLOTS))
            .collect();
        state.optimistic = candidates
            .get(value as usize % candidates.len().max(1))
            .copied();
    }

    /// Запоминает, что `Unchoke`/`Choke` пиру уже отправлен.
    pub(crate) fn set_am_choking(&self, id: u64, choking: bool) {
        if let Some(peer) = lk(&self.state).peers.get_mut(&id) {
            peer.am_choking = choking;
        }
    }

    /// Пир отказался от блока (`Cancel`): снимаем его из «в полёте».
    ///
    /// Иначе блок считался бы занятым до `BLOCK_TIMEOUT`, хотя его уже никто
    /// не шлёт: окно пира выглядело бы заполненным, а кусок — потерянным.
    pub(crate) fn on_cancel(&self, id: u64, index: u32, begin: u32) {
        let mut state = lk(&self.state);
        if let Some(peer) = state.peers.get_mut(&id) {
            peer.inflight.remove(&begin);
        }
        if let Some(buffer) = state.buffers.get_mut(&index) {
            buffer.inflight.remove(&(begin / BLOCK_SIZE));
        }
    }

    pub(crate) fn should_be_interested(&self, id: u64) -> bool {
        let state = lk(&self.state);
        let Some(peer) = state.peers.get(&id) else {
            return false;
        };
        if peer.am_interested || state.picker.is_complete() {
            return false;
        }
        let have = state.picker.have();
        (0..have.len()).any(|index| peer.have.get(index) && !have.get(index))
    }

    /// Сколько блоков можно запросить сейчас (с учётом лимита скорости).
    pub(crate) fn download_budget(&self, want: usize) -> usize {
        // Действует более строгий из двух лимитов: глобального и своего,
        // при этом глобальное ведро общее для всей сессии. Глобальный лимит
        // берём действующий — его уже учло расписание.
        let global = self.env.now.down_kib();
        let local = rd(&self.env.limits).down_kib;
        grant_download(
            &self.down_limiter,
            &self.env.shared.down,
            global,
            local,
            want,
        )
    }

    /// Подбирает блоки, которые надо запросить у пира.
    pub(crate) fn next_requests(&self, id: u64, want: usize) -> Vec<Request> {
        if want == 0 {
            return Vec::new();
        }
        let mut state = lk(&self.state);
        let (peer_choking, am_interested, mut owned, peer_have) = match state.peers.get(&id) {
            Some(peer) => (
                peer.peer_choking,
                peer.am_interested,
                peer.owned_piece,
                peer.have.clone(),
            ),
            None => return Vec::new(),
        };
        if peer_choking || !am_interested {
            return Vec::new();
        }
        let now = Instant::now();
        if owned.is_none() {
            // Сначала подбираем кусок, брошенный другим пиром (Choke или
            // разрыв): в нём уже лежат принятые блоки, и начинать заново —
            // значит выкинуть скачанное.
            let adopt = {
                let have = state.picker.have();
                state
                    .buffers
                    .iter()
                    .find(|(index, buffer)| {
                        buffer.owner == 0
                            && buffer.got > 0
                            && peer_have.get(**index as usize)
                            && !have.get(**index as usize)
                    })
                    .map(|(index, _)| *index)
            };
            if let Some(index) = adopt {
                if let Some(buffer) = state.buffers.get_mut(&index) {
                    buffer.owner = id;
                }
                owned = Some(index);
                if let Some(peer) = state.peers.get_mut(&id) {
                    peer.owned_piece = Some(index);
                }
            }
        }
        if owned.is_none() {
            // Куски, недавно не прошедшие проверку, временно не берём: иначе
            // на испорченном куске зацикливается всё, а остальные голодают.
            state.cooldown.retain(|_, entry| entry.until > now);
            let mut exclude: HashSet<usize> =
                state.cooldown.keys().map(|index| *index as usize).collect();
            let mut picked = state.picker.pick(&peer_have, &exclude);
            if picked.is_none() && !exclude.is_empty() {
                // Все доступные куски на паузе — лучше попробовать снова, чем
                // стоять без дела (например, в торренте из одного куска).
                exclude.clear();
                picked = state.picker.pick(&peer_have, &exclude);
            }
            if let Some(index) = picked {
                let size = self.meta.info.piece_size(index) as usize;
                state
                    .buffers
                    .entry(index as u32)
                    .or_insert_with(|| PieceBuffer::new(id, size));
                owned = Some(index as u32);
                if let Some(peer) = state.peers.get_mut(&id) {
                    peer.owned_piece = Some(index as u32);
                }
            }
        }
        let Some(index) = owned else {
            return Vec::new();
        };
        let mut requests = Vec::with_capacity(want);
        if let Some(buffer) = state.buffers.get_mut(&index) {
            for block in 0..buffer.total_blocks {
                if requests.len() >= want {
                    break;
                }
                if buffer.received[block as usize] || buffer.inflight.contains_key(&block) {
                    continue;
                }
                let begin = block * BLOCK_SIZE;
                let length = BLOCK_SIZE.min(buffer.data.len() as u32 - begin);
                buffer.inflight.insert(block, now);
                requests.push(Request {
                    index,
                    begin,
                    length,
                });
            }
        }
        if let Some(peer) = state.peers.get_mut(&id) {
            for request in &requests {
                peer.inflight.insert(request.begin, now);
            }
        }
        requests
    }

    /// Принимает блок; если кусок собран — возвращает его данные.
    pub(crate) fn on_block(
        &self,
        id: u64,
        index: u32,
        begin: u32,
        data: Vec<u8>,
    ) -> Result<Option<(u32, Vec<u8>)>, String> {
        // Торрент на паузе или в очереди: файлы открыты только для чтения,
        // поэтому поздний блок просто выбрасываем (кусок докачаем позже).
        if self.flags.paused() {
            return Ok(None);
        }
        let mut state = lk(&self.state);
        if let Some(peer) = state.peers.get_mut(&id) {
            peer.down_bytes += data.len() as u64;
            peer.inflight.remove(&begin);
        }
        // Скорость в интерфейсе считаем по проводным байтам, а не по
        // проверенным кускам: иначе на крупных кусках график идёт ступеньками,
        // а между кусками показывает честный ноль, хотя данные шли всё время.
        self.stats
            .wire_down
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        let Some(buffer) = state.buffers.get_mut(&index) else {
            return Ok(None);
        };
        if buffer.owner != id {
            return Ok(None);
        }
        if begin % BLOCK_SIZE != 0 {
            return Err("блок не выровнен по размеру".to_string());
        }
        let block = begin / BLOCK_SIZE;
        if block as usize >= buffer.received.len() {
            return Err("блок за пределами куска".to_string());
        }
        let offset = begin as usize;
        // Длину блока задаёт протокол: 16 КиБ, а у последнего блока куска —
        // остаток до его конца. Короткий блок раньше принимался как полный,
        // кусок «собирался» и заведомо не сходился по хешу, а виноватым
        // оказывался честный пир (ему штраф, потом бан).
        let expected = expected_block_len(buffer.data.len(), begin);
        if data.len() != expected {
            return Err(format!(
                "блок {begin}: ожидалось {expected} байт, получено {}",
                data.len()
            ));
        }
        buffer.inflight.remove(&block);
        if buffer.received[block as usize] {
            return Ok(None);
        }
        buffer.data[offset..offset + data.len()].copy_from_slice(&data);
        buffer.received[block as usize] = true;
        buffer.got += 1;
        let done = buffer.got >= buffer.total_blocks;
        // Блок пришёл раньше таймаута — канал держит больше, чем лежит в
        // полёте: расширяем окно (адаптация под BDP, см. `peer_window`).
        if let Some(peer) = state.peers.get_mut(&id) {
            peer.window = (peer.window + 1).min(REQUEST_WINDOW_MAX);
        }
        if !done {
            return Ok(None);
        }
        let mut collected = match state.buffers.remove(&index) {
            Some(buffer) => buffer,
            None => return Ok(None),
        };
        let full = std::mem::take(&mut collected.data);
        if let Some(peer) = state.peers.get_mut(&id) {
            if peer.owned_piece == Some(index) {
                peer.owned_piece = None;
            }
        }
        Ok(Some((index, full)))
    }

    /// Проверяет SHA-1 куска, пишет его на диск и обновляет состояние.
    pub(crate) fn complete_piece(
        self: &Arc<Self>,
        index: u32,
        data: &[u8],
    ) -> Result<bool, String> {
        let expected = match self.meta.info.pieces.get(index as usize) {
            Some(hash) => *hash,
            None => return Err("кусок за пределами торрента".to_string()),
        };
        let mut hasher = Sha1::new();
        hasher.update(data);
        let digest = hasher.finalize();
        let valid = digest.as_slice() == expected.as_bytes().as_slice();
        {
            let mut state = lk(&self.state);
            // Владельцев куска запоминаем ДО очистки `owned_piece`: иначе в
            // ветке «хэш не сошёлся» искать их уже негде, и бан вредного пира
            // никогда не срабатывал (мёртвый код).
            let mut owners: Vec<(u64, SocketAddr)> = Vec::new();
            for (peer_id, peer) in state.peers.iter_mut() {
                if peer.owned_piece == Some(index) {
                    owners.push((*peer_id, peer.addr));
                    peer.owned_piece = None;
                    peer.inflight.clear();
                }
            }
            if valid {
                state.picker.mark_have(index as usize);
                state.cooldown.remove(&index);
            } else {
                state.picker.release(index as usize);
                // Кусок испорчен: откладываем его с растущей паузой, чтобы не
                // зациклиться на нём и успеть скачать остальные.
                let entry = state
                    .cooldown
                    .entry(index)
                    .or_insert_with(|| PieceCooldown {
                        until: Instant::now(),
                        strikes: 0,
                    });
                entry.strikes = entry.strikes.saturating_add(1);
                let pause = 1500u64.saturating_mul(entry.strikes as u64).min(10_000);
                entry.until = Instant::now() + Duration::from_millis(pause);
                // Вредный пир: второй испорченный кусок с того же адреса —
                // бан на 10 минут и разрыв сессии. Паузы куска мало: пир
                // портит его снова и снова.
                for (peer_id, addr) in owners {
                    let strikes = state.bad_pieces.entry(addr).or_insert(0);
                    *strikes = strikes.saturating_add(1);
                    if *strikes >= 2 {
                        state
                            .banned
                            .insert(addr, Instant::now() + Duration::from_secs(600));
                        state.peers.remove(&peer_id);
                    }
                }
            }
        }
        if !valid {
            return Ok(false);
        }
        let offset = self.meta.info.piece_offset(index as usize);
        disk(|| -> Result<(), String> {
            let mut storage = lk(&self.storage);
            if storage.writes_released() {
                // Файлы успели закрыть на запись (пауза, завершение, перепроверка):
                // перед записью куска возвращаем дескрипторы в режим записи.
                storage
                    .acquire_writes()
                    .map_err(|err| format!("не удалось открыть файлы для записи: {err}"))?;
            }
            storage
                .write_at(offset, data)
                .map_err(|err| format!("не удалось записать кусок {index}: {err}"))?;
            Ok(())
        })?;
        // Счётчик скачанного растёт только за проверенные куски: иначе при
        // повторных загрузках он уходит далеко за размер торрента.
        self.stats
            .downloaded
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.stats
            .have_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.stats.pieces_have.fetch_add(1, Ordering::Relaxed);
        let _ = self.have_tx.send(index);
        // Готовность считается только по нужным кускам: невыбранные файлы
        // могут остаться на диске недокачанными и торренту не мешают.
        if self.is_complete() {
            self.mark_complete();
        }
        Ok(true)
    }

    fn mark_complete(self: &Arc<Self>) {
        // Всё нужное скачано: файлы больше не пишутся, поэтому отпускаем их,
        // чтобы Windows разрешила запускать `.exe` и открывать их в других
        // программах. Раздача продолжает работать — чтение не блокируется.
        if let Err(message) = self.release_writes() {
            let _ = self.env.events.send(EngineEvent::Error {
                id: self.id,
                message,
            });
        }
        let seed = rd(&self.env.config).seed_after_complete;
        let state = if seed {
            TorrentState::Seeding
        } else {
            TorrentState::Completed
        };
        *lk(&self.stats.state) = state;
        let _ = self
            .env
            .events
            .send(EngineEvent::StateChanged { id: self.id, state });
        let name = rd(&self.stats.name).clone();
        let _ = self
            .env
            .events
            .send(EngineEvent::Completed { id: self.id, name });
        // Трекер должен узнать о завершении сразу, а не через interval (до
        // 30 минут): будим цикл объявлений, чтобы он отправил event=completed.
        self.wake_announcer();
    }

    // -- выбор файлов -------------------------------------------------------

    /// Применяет новый набор нужных кусков без уведомления о состоянии.
    pub(crate) fn set_wanted(&self, selection: &Selection) {
        *wr(&self.selection) = selection.clone();
        let mut state = lk(&self.state);
        let wanted = selection.pieces();
        state.picker.set_wanted(wanted);
        // Приоритеты файлов задают порядок загрузки кусков: высокий приоритет
        // качается первым, низкий — когда другого выбора нет.
        state.picker.set_levels(selection.levels());
        // Ненужные куски возвращаем в пул и выбрасываем недоделанные буферы;
        // уже полученные данные при этом остаются на диске.
        let mut dropped: Vec<u32> = Vec::new();
        for index in 0..wanted.len() {
            if wanted.get(index) {
                continue;
            }
            if state.picker.status(index) != PieceStatus::Have {
                state.picker.release(index);
                state.buffers.remove(&(index as u32));
                dropped.push(index as u32);
            }
        }
        if dropped.is_empty() {
            return;
        }
        for peer in state.peers.values_mut() {
            if let Some(index) = peer.owned_piece {
                if dropped.contains(&index) {
                    peer.owned_piece = None;
                    peer.inflight.clear();
                }
            }
        }
    }

    /// Применяет новый выбор и пересчитывает состояние (Downloading/Completed).
    pub(crate) fn apply_selection(self: &Arc<Self>, selection: &Selection) {
        self.set_wanted(selection);
        self.refresh_after_selection();
    }

    /// Сколько байт нужных файлов ещё не скачано (для объявления трекеру).
    pub(crate) fn wanted_left(&self) -> u64 {
        let wanted_bytes = self.stats.wanted_bytes.load(Ordering::Relaxed);
        let selection = rd(&self.selection);
        let state = lk(&self.state);
        let have_wanted =
            crate::selection::wanted_downloaded(&self.meta.info, state.picker.have(), &selection);
        drop(state);
        wanted_bytes.saturating_sub(have_wanted)
    }

    /// Пересчитывает состояние после смены выбора файлов.
    fn refresh_after_selection(self: &Arc<Self>) {
        if self.flags.paused() {
            return;
        }
        let complete = self.is_complete();
        if !complete {
            // Торрент снова стал недокачанным (расширили выбор файлов или
            // проверка нашла пропуски): после следующего завершения трекер
            // должен снова получить event=completed.
            self.completed_announced.store(false, Ordering::Relaxed);
        }
        let seed = rd(&self.env.config).seed_after_complete;
        let next = match (complete, seed) {
            (true, true) => TorrentState::Seeding,
            (true, false) => TorrentState::Completed,
            (false, _) => TorrentState::Downloading,
        };
        // Запись нужна только пока идёт загрузка. Завершённый или раздающий
        // торрент держит файлы только для чтения (см. `release_writes`).
        if next == TorrentState::Downloading {
            if let Err(message) = self.acquire_writes() {
                let _ = self.env.events.send(EngineEvent::Error {
                    id: self.id,
                    message,
                });
            }
        } else if let Err(message) = self.release_writes() {
            let _ = self.env.events.send(EngineEvent::Error {
                id: self.id,
                message,
            });
        }
        // Всё нужное уже на диске: будим цикл объявлений, чтобы трекер
        // получил актуальный `left` (и `event=completed` при первом выходе в
        // готовность) сразу, а не через интервал. Побудка нужна и тогда, когда
        // состояние не меняется: раздающий торрент после сужения выбора
        // объявляет новый остаток тем же состоянием `Seeding`.
        if complete {
            self.wake_announcer();
        }
        let current = *lk(&self.stats.state);
        if current == next {
            return;
        }
        *lk(&self.stats.state) = next;
        let _ = self.env.events.send(EngineEvent::StateChanged {
            id: self.id,
            state: next,
        });
    }

    // -- отдача -------------------------------------------------------------

    /// Читает запрошенный блок с диска для отправки пиру.
    pub(crate) fn upload(&self, index: u32, begin: u32, length: u32) -> Result<Vec<u8>, String> {
        if length == 0 || length > 256 * 1024 {
            return Err("некорректная длина запроса".to_string());
        }
        let piece_size = self.meta.info.piece_size(index as usize);
        if begin.saturating_add(length) > piece_size {
            return Err("запрос выходит за границы куска".to_string());
        }
        {
            let state = lk(&self.state);
            if state.picker.status(index as usize) != crate::picker::PieceStatus::Have {
                return Err("куска нет".to_string());
            }
        }
        if !self.allow_upload(length as usize) {
            return Err("превышен лимит отдачи".to_string());
        }
        let offset = self.meta.info.piece_offset(index as usize) + begin as u64;
        disk(|| {
            let storage = lk(&self.storage);
            storage
                .read_at(offset, length as usize)
                .map_err(|err| format!("не удалось прочитать кусок {index}: {err}"))
        })
    }

    /// Откладывает запрос блока до появления бюджета отдачи.
    ///
    /// Молча отбросить запрос — значит получить «пачку и тишину»: пир
    /// повторит его, а полоса так и не выйдет на выставленный лимит (D10).
    pub(crate) fn defer_upload(&self, id: u64, index: u32, begin: u32, length: u32) {
        const MAX_PENDING_UPLOADS: usize = 32;
        if let Some(peer) = lk(&self.state).peers.get_mut(&id) {
            if peer.pending_uploads.len() < MAX_PENDING_UPLOADS {
                peer.pending_uploads.push_back((index, begin, length));
            }
        }
    }

    /// Берёт следующий отложенный запрос, если бюджет отдачи уже есть.
    pub(crate) fn next_pending_upload(&self, id: u64) -> Option<(u32, u32, u32)> {
        if !self.can_upload_now() {
            return None;
        }
        lk(&self.state)
            .peers
            .get_mut(&id)
            .and_then(|peer| peer.pending_uploads.pop_front())
    }

    /// Есть ли в ведре отдачи место хотя бы на один блок.
    ///
    /// Нужно пиру: если лимит исчерпан, честнее разчокнуть его позже, чем
    /// молча глотать запросы и заставлять повторять их в цикле.
    pub(crate) fn can_upload_now(&self) -> bool {
        let global = self.env.now.up_kib();
        let local = rd(&self.env.limits).up_kib;
        if global == 0 && local == 0 {
            return true;
        }
        let block = BLOCK_SIZE as f64;
        let per_second = effective_limit(global, local) as f64 * 1024.0 / block;
        if local != 0 && lk(&self.up_limiter).available(per_second, 64.0) < 1.0 {
            return false;
        }
        if global == 0 {
            return true;
        }
        let global_per_second = global as f64 * 1024.0 / block;
        lk(&self.env.shared.up).available(global_per_second, 64.0) >= 1.0
    }

    fn allow_upload(&self, length: usize) -> bool {
        let global = self.env.now.up_kib();
        let local = rd(&self.env.limits).up_kib;
        grant_upload(&self.up_limiter, &self.env.shared.up, global, local, length)
    }

    pub(crate) fn add_uploaded(&self, id: u64, length: usize) {
        self.stats
            .uploaded
            .fetch_add(length as u64, Ordering::Relaxed);
        if let Some(peer) = lk(&self.state).peers.get_mut(&id) {
            peer.up_bytes += length as u64;
        }
    }

    // -- статистика ---------------------------------------------------------

    /// Пересчитывает скорости пиров и собирает снимок списка пиров.
    pub(crate) fn sync_peer_view(&self) {
        let mut state = lk(&self.state);
        let now = Instant::now();
        let piece_count = self.meta.info.piece_count().max(1);
        let mut views = Vec::with_capacity(state.peers.len());
        for peer in state.peers.values_mut() {
            let elapsed = now.saturating_duration_since(peer.sample_at).as_secs_f64();
            let instant_down = (peer.down_bytes - peer.last_down) as f64 / elapsed.max(0.05);
            let instant_up = (peer.up_bytes - peer.last_up) as f64 / elapsed.max(0.05);
            peer.down_rate = peer.down_rate * 0.5 + instant_down * 0.5;
            peer.up_rate = peer.up_rate * 0.5 + instant_up * 0.5;
            peer.last_down = peer.down_bytes;
            peer.last_up = peer.up_bytes;
            peer.sample_at = now;
            let have = peer.have.count();
            views.push(super::PeerView {
                addr: peer.addr.to_string(),
                client: peer.client.clone(),
                down_rate: peer.down_rate,
                up_rate: peer.up_rate,
                progress: have as f64 / piece_count as f64,
                is_seed: have >= piece_count,
            });
        }
        views.sort_by(|left, right| {
            right
                .down_rate
                .partial_cmp(&left.down_rate)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let connected = views.len() as u32;
        // «Известно» — сколько адресов мы получили от трекера и ещё можем
        // использовать, а не только те, что сейчас в очереди.
        let known = state.known.len().max(state.seen.len()) as u32;
        drop(state);
        *wr(&self.stats.peers) = views;
        self.stats
            .peers_connected
            .store(connected, Ordering::Relaxed);
        self.stats.peers_known.store(known, Ordering::Relaxed);
    }

    // -- ошибки обмена ------------------------------------------------------

    /// Переводит торрент в `Error`, если обмен ещё не начался. Если пиры уже
    /// подключены, объявление трекеру не критично — ошибку только запоминаем
    /// как текст последней неудачи и не мешаем загрузке.
    pub(crate) fn report_tracker_failure(&self, message: &str) {
        // Проверяем не только байты на диске, но и текущие пиры: если обмен уже
        // идёт, недоступность части трекеров не должна ронять торрент в Error.
        if self.stats.have_bytes.load(Ordering::Relaxed) > 0 {
            return;
        }
        let connected = lk(&self.state).peers.len();
        if connected > 0 {
            return;
        }
        if *lk(&self.stats.state) == TorrentState::Error {
            return;
        }
        let text = format!("трекер недоступен: {message}");
        *wr(&self.stats.error) = Some(text.clone());
        self.stats.tracker_error.store(true, Ordering::Relaxed);
        *lk(&self.stats.state) = TorrentState::Error;
        let _ = self.env.events.send(EngineEvent::StateChanged {
            id: self.id,
            state: TorrentState::Error,
        });
        let _ = self.env.events.send(EngineEvent::Error {
            id: self.id,
            message: text,
        });
    }

    /// Учитывает сбой одного трекера и решает, пора ли показывать общую ошибку.
    ///
    /// Торрент становится `Error`, только если `все` его трекеры сейчас
    /// недоступны (и это не единичный сетевой сбой, а серия/явный отказ).
    /// Один недоступный IPv6-трекер при живых IPv4-трекерах — лишь статус в
    /// списке трекеров, а не ошибка всего торрента.
    pub(crate) fn note_tracker_failure(&self, url: &str, message: &str, refusal: bool) {
        let url_message = format!("{url}: {message}");
        let failures = self.stats.tracker_failed(url, &url_message);
        let statuses = self.stats.tracker_statuses();
        let all_failed = !statuses.is_empty()
            && statuses
                .iter()
                .all(|status| status.state == crate::engine::TrackerHealthState::Error);
        let threshold = refusal
            || failures >= 2
            || statuses
                .iter()
                .any(|status| status.consecutive_failures >= 2);
        if all_failed && threshold {
            let summary = if statuses.len() == 1 {
                url_message
            } else {
                format!("все трекеры недоступны ({}): {url_message}", statuses.len())
            };
            self.report_tracker_failure(&summary);
        }
    }

    /// Снимает ошибку трекера, когда объявление снова прошло.
    ///
    /// Снимается только ошибка трекерного происхождения: ошибку диска или
    /// метаданных успешный announce затирать не должен.
    pub(crate) fn clear_tracker_failure(&self) {
        if !self.stats.tracker_error.swap(false, Ordering::Relaxed) {
            return;
        }
        *wr(&self.stats.error) = None;
        if *lk(&self.stats.state) != TorrentState::Error {
            return;
        }
        let complete = self.is_complete();
        if !complete {
            // Торрент снова стал недокачанным (расширили выбор файлов или
            // проверка нашла пропуски): после следующего завершения трекер
            // должен снова получить event=completed.
            self.completed_announced.store(false, Ordering::Relaxed);
        }
        let seed = rd(&self.env.config).seed_after_complete;
        let next = match (complete, seed) {
            (true, true) => TorrentState::Seeding,
            (true, false) => TorrentState::Completed,
            (false, _) => TorrentState::Downloading,
        };
        *lk(&self.stats.state) = next;
        let _ = self.env.events.send(EngineEvent::StateChanged {
            id: self.id,
            state: next,
        });
    }

    // -- фоновые циклы ------------------------------------------------------

    async fn drive_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(DRIVE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if self.stopping() {
                break;
            }
            if self.flags.paused() {
                continue;
            }
            self.promote_retries();
            let max = self.dial_limit();
            let (active, connecting) = {
                let state = lk(&self.state);
                (state.peers.len(), state.connecting)
            };
            let free = max.saturating_sub(active + connecting).min(CONNECT_BURST);
            for _ in 0..free {
                let Some(addr) = self.take_candidate() else {
                    break;
                };
                let runtime = self.clone();
                tokio::spawn(async move { peer::connect(runtime, addr).await });
            }
        }
    }

    /// Цикл DHT: забирает найденных пиров и время от времени анонсирует порт.
    ///
    /// Работает и на паузе: найденные адреса просто копятся в списке
    /// кандидатов, а обмен начнётся после возобновления.
    async fn dht_loop(self: Arc<Self>) {
        let mut poll = tokio::time::interval(DHT_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut announce_at = Instant::now();
        loop {
            poll.tick().await;
            if self.stopping() {
                break;
            }
            // Пауза — это и запрет на DHT-анонс: иначе трекер/сеть видят нас
            // активными, хотя пользователь остановил торрент (D26).
            if self.flags.paused() {
                continue;
            }
            let Some(node) = rd(&self.env.dht).clone() else {
                continue;
            };
            // DHT отдаёт готовые адреса; кондуктору нужен тип трекера.
            let found: Vec<PeerAddr> = node
                .take_peers(&self.meta.info_hash)
                .into_iter()
                .map(|addr| PeerAddr {
                    ip: addr.ip(),
                    port: addr.port(),
                })
                .collect();
            if !found.is_empty() {
                self.add_candidates(found);
            }
            if Instant::now() < announce_at {
                continue;
            }
            let port = self.env.port;
            // Порт 0 — входящих подключений нет, анонсировать нечего.
            if port == 0 {
                announce_at = Instant::now() + DHT_POLL;
                continue;
            }
            announce_at = Instant::now() + DHT_ANNOUNCE;
            let hash = self.meta.info_hash;
            let node = node.clone();
            // Сетевой раунд `get_peers` — в отдельной задаче, чтобы не
            // задерживать опрос уже известных пиров.
            tokio::spawn(async move {
                let _ = node.announce(hash, port).await;
            });
        }
    }

    /// Цикл веб-сидов (BEP 19): добирает недостающие куски по HTTP.
    ///
    /// Кусок занимается у планировщика так же, как под пира, поэтому сеть и
    /// веб-сид не качают одно и то же. Работаем по одному куску за раз:
    /// серверы из `url-list` обычно узкие, а параллельность внутри одного
    /// сервера настраивается в `web_seed::WebSeedConfig`.
    async fn web_seed_loop(self: Arc<Self>) {
        let mut proxy = rd(&self.env.config).proxy.clone();
        let mut seeds = self.web_seeds(proxy.as_deref());
        let mut next_seed = 0usize;
        let mut partial: Option<PartialPiece> = None;
        loop {
            if self.stopping() {
                self.drop_partial(&mut partial);
                return;
            }
            let (enabled, proxy_now) = {
                let config = rd(&self.env.config);
                (config.web_seeds, config.proxy.clone())
            };
            // Выключили на ходу — не выходим: настройку могут вернуть обратно.
            if !enabled {
                tokio::time::sleep(WEB_SEED_IDLE).await;
                continue;
            }
            if proxy_now != proxy {
                proxy = proxy_now;
                seeds = self.web_seeds(proxy.as_deref());
                next_seed = 0;
            }
            if seeds.is_empty() {
                self.drop_partial(&mut partial);
                return;
            }
            if self.flags.paused() {
                // На паузе недокачанный кусок отпускаем: его данные ещё не
                // проверены и на диск не попали.
                self.drop_partial(&mut partial);
                tokio::time::sleep(WEB_SEED_IDLE).await;
                continue;
            }
            // Лимит скорости загрузки общий для пиров и веб-сидов: если ведро
            // пустое, ждём, а не качаем мимо лимита.
            let block = BLOCK_SIZE as usize;
            // Лимит выдаёт не больше 64 блоков за раз, а кусок обычно больше
            // (до 4 МиБ). Поэтому кусок собирается из нескольких Range-запросов:
            // просить целый кусок по частичному гранту — обход лимита.
            if partial.is_none() {
                let Some(index) = self.claim_seed_piece() else {
                    if self.is_complete() {
                        return;
                    }
                    tokio::time::sleep(WEB_SEED_IDLE).await;
                    continue;
                };
                let Some((offset, len)) = self.piece_window(index) else {
                    lk(&self.state).picker.release(index as usize);
                    tokio::time::sleep(WEB_SEED_IDLE).await;
                    continue;
                };
                partial = Some(PartialPiece {
                    index,
                    offset,
                    data: vec![0u8; len as usize],
                    filled: 0,
                });
            }
            let Some(piece) = partial.as_mut() else {
                // Ветка выше только что создала `PartialPiece`, так что сюда
                // попасть нельзя; но паниковать в фоновой задаче нельзя —
                // выходим тихо, следующий тик начнёт кусок заново.
                return;
            };
            let remaining_blocks = (piece.data.len() - piece.filled).div_ceil(block);
            let budget = self.seed_download_budget(remaining_blocks);
            if budget == 0 {
                tokio::time::sleep(WEB_SEED_IDLE).await;
                continue;
            }
            let chunk = (budget * block).min(piece.data.len() - piece.filled);
            let seed = &seeds[next_seed % seeds.len()];
            let fetched = tokio::time::timeout(
                WEB_SEED_DEADLINE,
                seed.fetch_range(piece.offset + piece.filled as u64, chunk as u32),
            )
            .await;
            let data = match fetched {
                Ok(Ok(data)) if data.len() == chunk => data,
                // Сервер не отдал запрошенный кусок Range целиком: отпускаем
                // кусок в пул и пробуем следующий — возможно, он отзывчивее.
                _ => {
                    let index = piece.index;
                    partial = None;
                    lk(&self.state).picker.release(index as usize);
                    next_seed = next_seed.wrapping_add(1);
                    tokio::time::sleep(WEB_SEED_RETRY).await;
                    continue;
                }
            };
            // Скорость считаем по тем же проводным байтам, что и у пиров:
            // иначе загрузка с веб-сида шла бы «мимо» счётчика и скорость в
            // интерфейсе показывала ноль, хотя файлы качались.
            self.stats
                .wire_down
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            piece.data[piece.filled..piece.filled + data.len()].copy_from_slice(&data);
            piece.filled += data.len();
            if piece.filled < piece.data.len() {
                // Кусок собран не полностью: остаток заберём на следующем витке,
                // когда в ведре лимита появятся токены.
                continue;
            }
            let index = piece.index;
            let data = std::mem::take(&mut piece.data);
            partial = None;
            match self.complete_piece(index, &data) {
                Ok(true) => {}
                // Хэш не сошёлся: кусок уже отложен планировщиком с паузой.
                Ok(false) => next_seed = next_seed.wrapping_add(1),
                Err(message) => {
                    let _ = self.env.events.send(EngineEvent::Error {
                        id: self.id,
                        message,
                    });
                    tokio::time::sleep(WEB_SEED_RETRY).await;
                }
            }
        }
    }

    /// Отпускает недокачанный кусок обратно в планировщик.
    fn drop_partial(&self, partial: &mut Option<PartialPiece>) {
        if let Some(piece) = partial.take() {
            lk(&self.state).picker.release(piece.index as usize);
        }
    }

    /// Клиенты веб-сидов из `url-list` метаинфо; битые URL молча отбрасываем.
    fn web_seeds(&self, proxy: Option<&str>) -> Vec<crate::web_seed::WebSeed> {
        self.meta
            .url_list
            .iter()
            .filter_map(|url| {
                crate::web_seed::WebSeed::new(url, proxy, crate::web_seed::WebSeedConfig::default())
                    .ok()
            })
            .collect()
    }

    /// Списывает из лимитов загрузки бюджет одного куска (в блоках по
    /// [`BLOCK_SIZE`]); `0` означает «ведро пустое, надо подождать».
    fn seed_download_budget(&self, blocks: usize) -> usize {
        let global = self.env.now.down_kib();
        let local = rd(&self.env.limits).down_kib;
        grant_download(
            &self.down_limiter,
            &self.env.shared.down,
            global,
            local,
            blocks,
        )
    }

    /// Занимает у планировщика один нужный кусок под загрузку с веб-сида.
    fn claim_seed_piece(&self) -> Option<u32> {
        // Веб-сид отдаёт любой кусок целиком, поэтому «что есть у пира» —
        // полная карта; дальше решает планировщик (нужные, редкость, паузы).
        let full = Bitfield::all_set(self.meta.info.piece_count());
        let mut state = lk(&self.state);
        state
            .picker
            .pick(&full, &HashSet::new())
            .map(|index| index as u32)
    }

    /// Смещение куска в файле и его длина (последний кусок короче остальных).
    fn piece_window(&self, index: u32) -> Option<(u64, u32)> {
        let offset = self.meta.info.piece_offset(index as usize);
        let total = self.meta.info.total_length;
        if offset >= total {
            return None;
        }
        let len = (total - offset).min(u64::from(self.meta.info.piece_length));
        let len = u32::try_from(len).ok().filter(|len| *len > 0)?;
        Some((offset, len))
    }

    /// Сообщает трекеру, что мы уходим (`event=stopped`).
    ///
    /// Пауза, удаление и закрытие клиента раньше просто засыпали: трекер
    /// продолжал числить нас пиром до собственного таймаута.
    async fn announce_stopped(&self, url: &str) {
        let request = AnnounceRequest {
            info_hash: self.meta.info_hash,
            peer_id: self.env.peer_id,
            port: self.env.port,
            uploaded: self.stats.uploaded.load(Ordering::Relaxed),
            downloaded: self.stats.downloaded.load(Ordering::Relaxed),
            left: self.wanted_left(),
            event: Some(AnnounceEvent::Stopped),
            num_want: Some(0),
            key: None,
        };
        let Ok(http) = self.env.http.get() else {
            return;
        };
        let _ = tracker::announce(&http, url, &request, Duration::from_secs(5)).await;
    }

    async fn tracker_loop(self: Arc<Self>, url: String) {
        let mut first = true;
        let mut failures: u32 = 0;
        let mut stopped = false;
        loop {
            if self.stopping() {
                if !stopped {
                    self.announce_stopped(&url).await;
                }
                break;
            }
            // Адрес могли убрать из списка вручную — цикл больше не нужен.
            if !rd(&self.stats.trackers).contains(&url) {
                if !stopped {
                    self.announce_stopped(&url).await;
                }
                break;
            }
            if self.flags.paused() {
                if !stopped {
                    self.announce_stopped(&url).await;
                    stopped = true;
                }
                tokio::time::sleep(Duration::from_millis(700)).await;
                continue;
            }
            if stopped {
                // Вернулись в работу: трекер снова должен видеть нас активными.
                first = true;
                stopped = false;
            }
            // `left` и признак завершения — по нужным файлам: трекер ждёт
            // остаток именно того, что пользователь выбрал скачать.
            let left = self.wanted_left();
            let complete = self.is_complete();
            if !complete {
                // Торрент снова стал недокачанным (расширили выбор файлов или
                // проверка нашла пропуски): после следующего завершения трекер
                // должен снова получить event=completed.
                self.completed_announced.store(false, Ordering::Relaxed);
            }
            // Флаг завершения ставим только после успешного announce (D21):
            // иначе первая же сетевая ошибка «съедала» event=completed навсегда.
            let completed_now = complete && !self.completed_announced.load(Ordering::Relaxed);
            let event = if first {
                Some(AnnounceEvent::Started)
            } else if completed_now {
                Some(AnnounceEvent::Completed)
            } else {
                None
            };
            let request = AnnounceRequest {
                info_hash: self.meta.info_hash,
                peer_id: self.env.peer_id,
                port: self.env.port,
                uploaded: self.stats.uploaded.load(Ordering::Relaxed),
                downloaded: self.stats.downloaded.load(Ordering::Relaxed),
                left,
                event,
                num_want: Some(ANNOUNCE_NUM_WANT),
                key: None,
            };
            let result = match self.env.http.get() {
                Ok(http) => tracker::announce(&http, &url, &request, Duration::from_secs(25)).await,
                Err(err) => Err(tracker::TrackerError::Network(err)),
            };
            match result {
                Ok(response) => {
                    first = false;
                    failures = 0;
                    if completed_now {
                        self.completed_announced.store(true, Ordering::Relaxed);
                    }
                    self.stats.tracker_succeeded(&url, response.peers.len());
                    self.clear_tracker_failure();
                    self.add_candidates(response.peers);
                    // Размер роя по данным трекера: собственный счётчик пиров
                    // упирается в лимит подключений, а здесь видно, сколько
                    // сидов и личеров в торренте вообще. Трекер вправе не
                    // сообщать эти числа — тогда оставляем прежнюю оценку.
                    if let Some(seeds) = response.seeds {
                        self.stats.swarm_seeds.store(seeds, Ordering::Relaxed);
                    }
                    if let Some(leechers) = response.leechers {
                        self.stats.swarm_leechers.store(leechers, Ordering::Relaxed);
                    }
                    // min_interval — нижняя граница от трекера: игнорировать её
                    // значит добиться бана (D24).
                    let interval = response
                        .interval
                        .max(response.min_interval.unwrap_or(0))
                        .clamp(30, 1800);
                    // Завершение из-за смены выбора файлов будит нас раньше,
                    // чтобы `event=completed` ушёл сразу, а не через интервал.
                    wait_wake(&self.announce_pending, Duration::from_secs(interval)).await;
                }
                Err(err) => {
                    failures = failures.saturating_add(1);
                    // Явный отказ трекера (`failure reason`) — сразу сообщаем
                    // пользователю; сетевые сбои требуют пары попыток подряд.
                    let refusal = matches!(err, tracker::TrackerError::Failure(_));
                    self.note_tracker_failure(&url, &err.to_string(), refusal);
                    let wait = (30u64 * failures as u64).min(300);
                    // Побудка (завершение, смена выбора) сокращает и эту паузу:
                    // `event=completed` не должен ждать конца серии ошибок.
                    wait_wake(&self.announce_pending, Duration::from_secs(wait)).await;
                }
            }
        }
        // Освобождаем слот: если адрес вернут в список, цикл запустится снова.
        lk(&self.announcing).remove(&url);
    }
}

// ---------------------------------------------------------------------------
// Ожидание побудки
// ---------------------------------------------------------------------------

/// Ждёт побудки не дольше `limit`, не теряя её, если она пришла раньше.
///
/// `Notify::notify_waiters()` — не буфер: если адресат в этот момент не ждёт
/// (`notified()` ещё не создан), уведомление просто пропадает. Цикл объявлений
/// как раз часто занят: пока ответ трекера в пути, ожидание не создано, и
/// `event=completed` задерживался бы на весь интервал (30–1800 с). Поэтому
/// единственный канал побудки — флаг, который проверяется не реже, чем раз в
/// [`WAKE_POLL`]: уведомление не может потеряться, а цена — не более одного
/// короткого пробуждения таймера на этот интервал.
pub(crate) async fn wait_wake(pending: &AtomicBool, limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        if pending.swap(false, Ordering::Relaxed) {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        tokio::time::sleep(left.min(WAKE_POLL)).await;
    }
}

/// Как часто перепроверяем флаг побудки, пока ждём интервал трекера.
const WAKE_POLL: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------------
// Установка торрента и получение метаданных magnet
// ---------------------------------------------------------------------------

/// Готовит хранилище, создаёт рантайм и запускает его задачи.
pub(crate) fn install(handle: &Arc<TorrentHandle>, meta: Metainfo) -> Result<(), String> {
    // Выбор файлов: заданный заранее (для magnet — после метаданных) или
    // полный по умолчанию.
    let pending_files = lk(&handle.pending_files).take();
    let pending_priorities = lk(&handle.pending_priorities).take();
    let selection = match (pending_files, pending_priorities) {
        // Явный список файлов важнее приоритетов, которые могли задать раньше.
        (Some(files), _) => Selection::from_files(&meta.info, Some(&files))
            .ok_or_else(|| "не выбран ни один файл".to_string())?,
        // Приоритеты задают и набор нужных файлов, и порядок их загрузки.
        (None, Some(priorities)) => Selection::from_priorities(&meta.info, &priorities)
            .ok_or_else(|| "неверное число приоритетов файлов".to_string())?,
        (None, None) => {
            let existing = rd(&handle.selection).clone();
            if existing.is_empty() {
                Selection::all(&meta.info)
            } else {
                existing
            }
        }
    };
    // Раскладка файлов (1.10): корневая папка раздачи добавляется или убирается
    // здесь, до создания хранилища. Смещения и хэши кусков не меняются, поэтому
    // проверка данных и раздача работают как раньше.
    let paths = super::layout_paths(&meta.info.name, &meta.info.files, handle.content_layout);
    let mut storage_info = meta.info.clone();
    for (file, path) in storage_info.files.iter_mut().zip(paths.iter()) {
        file.path = path.clone();
    }
    let storage = Storage::prepare(&handle.save_dir, &storage_info)
        .map_err(|err| format!("не удалось подготовить файлы: {err}"))?;
    handle.stats.set_meta(&meta, &paths);
    *wr(&handle.selection) = selection.clone();
    handle.stats.set_selection(&selection);
    let runtime = Runtime::new(
        handle.id,
        meta,
        storage,
        handle.stats.clone(),
        handle.flags.clone(),
        handle.env.clone(),
    );
    runtime.set_wanted(&selection);
    // Порядок кусков мог включить пользователь, пока метаданных ещё не было.
    runtime.set_sequential(handle.sequential.load(Ordering::Relaxed));
    *wr(&handle.meta) = Some(runtime.meta.clone());
    *lk(&handle.runtime) = Some(runtime.clone());
    runtime.start();
    // Трекер мог отказать, пока шёл запуск: не затираем Error состоянием
    // «скачивается», иначе бейдж врёт и торрент считается активным.
    let current = *lk(&handle.stats.state);
    if !matches!(
        current,
        TorrentState::Error
            | TorrentState::Checking
            | TorrentState::Paused
            | TorrentState::Completed
            // Очередь решает планировщик: без этого новый торрент на миг
            // становился «активным» в обход лимита, пока не вызван `schedule`.
            | TorrentState::Queued
    ) {
        handle.set_state(TorrentState::Downloading);
    }
    Ok(())
}

/// Запускает задачу получения метаданных magnet-ссылки.
pub(crate) fn start_metadata_fetch(handle: &Arc<TorrentHandle>) {
    let handle = handle.clone();
    tokio::spawn(async move { metadata_task(handle).await });
}

async fn metadata_task(handle: Arc<TorrentHandle>) {
    let info_hash: InfoHash = handle.info_hash;
    // Список трекеров мог быть переписан вручную после добавления magnet-ссылки;
    // начальный набор в него уже переписан при создании торрента.
    let trackers = rd(&handle.stats.trackers).clone();
    let display_name = handle
        .magnet
        .as_ref()
        .and_then(|magnet| magnet.display_name.clone());
    if trackers.is_empty() {
        handle.fail("в magnet-ссылке нет трекеров — метаданные взять негде");
        return;
    }
    let fetch = peer::MetadataFetch {
        info_hash,
        peer_id: handle.env.peer_id,
        timeout: Duration::from_secs(25),
    };
    let mut candidates: Vec<SocketAddr> = Vec::new();
    while !handle.flags.removed() && !handle.env.shutdown.load(Ordering::Relaxed) {
        if handle.flags.paused() {
            tokio::time::sleep(Duration::from_millis(700)).await;
            continue;
        }
        if handle.runtime_clone().is_some() {
            return;
        }
        if candidates.is_empty() {
            for url in trackers.iter().take(5) {
                if handle.flags.removed() {
                    return;
                }
                let request = AnnounceRequest {
                    info_hash,
                    peer_id: handle.env.peer_id,
                    port: handle.env.port,
                    uploaded: 0,
                    downloaded: 0,
                    left: 16 * 1024,
                    event: Some(AnnounceEvent::Started),
                    num_want: Some(ANNOUNCE_NUM_WANT),
                    key: None,
                };
                let result = match handle.env.http.get() {
                    Ok(http) => {
                        tracker::announce(&http, url, &request, Duration::from_secs(20)).await
                    }
                    Err(err) => Err(tracker::TrackerError::Network(err)),
                };
                match result {
                    Ok(response) => {
                        handle.stats.tracker_succeeded(url, response.peers.len());
                        for peer in response.peers {
                            let addr = SocketAddr::new(peer.ip, peer.port);
                            if peer.port != 0 && !candidates.contains(&addr) {
                                candidates.push(addr);
                            }
                        }
                    }
                    Err(err) => {
                        handle.stats.tracker_failed(url, &format!("{url}: {err}"));
                    }
                }
            }
            candidates.truncate(64);
        }
        let mut received: Option<Vec<u8>> = None;
        while let Some(addr) = candidates.pop() {
            if handle.flags.removed() || handle.flags.paused() {
                break;
            }
            if let Ok(raw) = peer::fetch_metadata(&fetch, addr).await {
                received = Some(raw);
                break;
            }
        }
        if let Some(raw) = received {
            match Metainfo::from_raw_info(&raw, trackers.clone(), display_name.as_deref()) {
                Ok(meta) if meta.info_hash == info_hash => match install(&handle, meta) {
                    Ok(()) => return,
                    Err(message) => {
                        handle.fail(message);
                        return;
                    }
                },
                Ok(_) => {
                    handle.fail("метаданные не совпали с info-hash");
                    return;
                }
                Err(err) => {
                    handle.fail(format!("некорректные метаданные: {err}"));
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(6)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_window_covers_all_peers_in_rounds() {
        // D17: 40 заинтересованных пиров, окно 8 — за 5 кругов данные должны
        // получить все, а не только первые восемь.
        let peers: Vec<u64> = (1..=40).collect();
        let mut cursor = 0usize;
        let mut served = std::collections::HashSet::new();
        for _ in 0..5 {
            let (window, next) = seed_window(&peers, cursor);
            assert_eq!(window.len(), UNCHOKE_SLOTS);
            served.extend(window);
            cursor = next;
        }
        assert_eq!(served.len(), 40, "каждый пир получает окно за 5 кругов");
    }

    #[test]
    fn retry_backoff_grows_and_caps() {
        assert_eq!(retry_delay(0), Duration::from_secs(5));
        assert_eq!(retry_delay(1), Duration::from_secs(10));
        assert_eq!(retry_delay(3), Duration::from_secs(40));
        assert_eq!(retry_delay(6), Duration::from_secs(300));
        assert_eq!(retry_delay(20), Duration::from_secs(300));
    }

    #[test]
    fn retry_backoff_survives_promotions_until_success() {
        let addr: SocketAddr = "127.0.0.1:6881".parse().unwrap();
        let mut retry = HashMap::new();
        let mut attempts = HashMap::new();
        let mut now = Instant::now();
        for expected in [5u64, 10, 20, 40, 80, 160, 300, 300] {
            let entry = schedule_retry_in(&mut retry, &mut attempts, addr, now);
            assert_eq!(
                entry.at.saturating_duration_since(now),
                Duration::from_secs(expected),
                "неверная пауза перед попыткой"
            );
            // promote_retries удаляет запись из очереди, но не трогает серию.
            retry.remove(&addr);
            now += Duration::from_millis(1);
        }
        // Успешная регистрация сбрасывает серию — следующая неудача снова 5 с.
        attempts.remove(&addr);
        let entry = schedule_retry_in(&mut retry, &mut attempts, addr, now);
        assert_eq!(
            entry.at.saturating_duration_since(now),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn bounded_addr_set_evicts_oldest_instead_of_clearing() {
        let mut set = BoundedAddrSet::new(2);
        let a: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let b: SocketAddr = "127.0.0.1:2".parse().unwrap();
        let c: SocketAddr = "127.0.0.1:3".parse().unwrap();
        let d: SocketAddr = "127.0.0.1:4".parse().unwrap();
        assert!(set.insert(a));
        assert!(set.insert(b));
        assert!(!set.insert(a), "повтор не должен менять порядок");
        assert!(set.insert(c));
        assert_eq!(set.len(), 2);
        let items: Vec<SocketAddr> = set.iter().copied().collect();
        assert_eq!(items, vec![b, c], "самый старый адрес a вытеснен");
        assert!(set.remove(&b));
        assert!(set.insert(d));
        let items: Vec<SocketAddr> = set.iter().copied().collect();
        assert_eq!(items, vec![c, d]);
    }

    #[test]
    fn piece_buffer_splits_into_blocks() {
        let buffer = PieceBuffer::new(1, 16 * 1024 + 100);
        assert_eq!(buffer.total_blocks, 2);
        assert_eq!(buffer.data.len(), 16 * 1024 + 100);
        let buffer = PieceBuffer::new(1, 16 * 1024);
        assert_eq!(buffer.total_blocks, 1);
    }

    #[test]
    fn expected_block_len_uses_remainder_of_last_block() {
        let piece_len = BLOCK_SIZE as usize * 2 + 1000;
        assert_eq!(expected_block_len(piece_len, 0), BLOCK_SIZE as usize);
        assert_eq!(
            expected_block_len(piece_len, BLOCK_SIZE),
            BLOCK_SIZE as usize
        );
        assert_eq!(expected_block_len(piece_len, BLOCK_SIZE * 2), 1000);
        // Начало за концом куска: ожидать нечего, такой блок будет отвергнут.
        assert_eq!(expected_block_len(piece_len, BLOCK_SIZE * 3), 0);
    }

    #[test]
    fn rate_limiter_accumulates_tokens() {
        let mut limiter = RateLimiter::new();
        limiter.refill(1000.0, 10.0);
        // Пустой бак: лимит начинает действовать строго, без подарков.
        assert!(!limiter.take(10.0));
        limiter.last = Instant::now() - Duration::from_secs(1);
        limiter.refill(1000.0, 10.0);
        // За секунду накоплен полный burst, но не больше него.
        assert!(limiter.take(10.0));
        assert!(!limiter.take(5.0));
        // Дробное накопление: 5 мс при 1000/с дают ровно 5 единиц.
        limiter.last = Instant::now() - Duration::from_millis(5);
        limiter.refill(1000.0, 10.0);
        assert!(limiter.take(5.0));
        assert!(!limiter.take(1.0));
    }

    /// Глобальное ведро одно на сессию: два торрента делят потолок, а не
    /// умножают его на своё количество.
    #[test]
    fn shared_limiter_caps_aggregate_download() {
        let shared = Mutex::new(RateLimiter::new());
        let first = Mutex::new(RateLimiter::new());
        let second = Mutex::new(RateLimiter::new());
        // Прошла секунда: при 64 КиБ/с в общем ведре четыре блока на всех.
        lk(&shared).last = Instant::now() - Duration::from_secs(1);
        let granted_first = grant_download(&first, &shared, 64, 0, 8);
        let granted_second = grant_download(&second, &shared, 64, 0, 8);
        assert_eq!(granted_first + granted_second, 4);
        // Ведро не доливается повторно в том же такте.
        assert_eq!(grant_download(&first, &shared, 64, 0, 8), 0);
    }

    /// Свой лимит торрента строже глобального: общее ведро его не разгоняет.
    #[test]
    fn torrent_limit_has_priority_over_global() {
        let shared = Mutex::new(RateLimiter::new());
        let own = Mutex::new(RateLimiter::new());
        // Глобально 1 МиБ/с (64 блока в секунду), торренту — 32 КиБ/с (2 блока).
        lk(&shared).last = Instant::now() - Duration::from_secs(10);
        lk(&own).last = Instant::now() - Duration::from_secs(10);
        let mut granted = 0;
        for _ in 0..10 {
            granted += grant_download(&own, &shared, 1024, 32, 64);
        }
        // За десять секунд торренту можно двадцать блоков, хотя общее ведро
        // готово отдать шестьдесят четыре.
        assert!((19..=20).contains(&granted), "granted = {granted}");
    }

    /// Отдача ограничивается тем же общим ведром сессии.
    #[test]
    fn shared_limiter_caps_aggregate_upload() {
        let shared = Mutex::new(RateLimiter::new());
        let first = Mutex::new(RateLimiter::new());
        let second = Mutex::new(RateLimiter::new());
        lk(&shared).last = Instant::now() - Duration::from_secs(1);
        // 64 КиБ/с — четыре блока по 16 КиБ в секунду на всю сессию.
        let block = BLOCK_SIZE as usize;
        let mut allowed = 0;
        for _ in 0..6 {
            if grant_upload(&first, &shared, 64, 0, block) {
                allowed += 1;
            }
            if grant_upload(&second, &shared, 64, 0, block) {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 4);
    }

    /// Нулевые лимиты — без ограничения; торрентный работает и без глобального.
    #[test]
    fn zero_limits_mean_no_limit() {
        let shared = Mutex::new(RateLimiter::new());
        let own = Mutex::new(RateLimiter::new());
        assert_eq!(grant_download(&own, &shared, 0, 0, 16), 16);
        assert!(grant_upload(&own, &shared, 0, 0, 512 * 1024));
        let shared = Mutex::new(RateLimiter::new());
        let own = Mutex::new(RateLimiter::new());
        lk(&own).last = Instant::now() - Duration::from_secs(1);
        // Без глобального потолка каждый торрент упирается в свой: 4 блока/с.
        assert_eq!(grant_download(&own, &shared, 0, 64, 16), 4);
    }

    /// Новое соединение стартует задушенным в обе стороны (BEP 3).
    ///
    /// Раньше мы считали, что «по умолчанию мы не душим», и вообще не слали
    /// `Unchoke` — из-за этого отдача всегда была нулевой, а мы выглядели для
    /// чужих клиентов как чистый личер, которого нечего держать в очереди.
    #[test]
    fn peer_record_starts_choked_in_both_directions() {
        let peer = PeerRecord::new("127.0.0.1:6881".parse().unwrap(), 10);
        assert!(peer.peer_choking, "пир не должен раздавать до Unchoke");
        assert!(peer.am_choking, "мы не должны раздавать до своего Unchoke");
        assert!(!peer.am_interested);
        assert_eq!(peer.have.len(), 10);
        assert_eq!(peer.window, REQUEST_WINDOW, "окно запросов стартовое");
    }

    /// Побудка не теряется, если пришла до того, как цикл начал ждать.
    ///
    /// Ровно эта гонка роняла `selection` на медленном CI: `notify_waiters()`
    /// в такой ситуации пропадает, и `event=completed` ждал бы полный интервал
    /// трекера (30 с), хотя всё нужное уже на диске.
    #[tokio::test]
    async fn wake_before_waiting_is_not_lost() {
        let pending = AtomicBool::new(true);
        let started = Instant::now();
        wait_wake(&pending, Duration::from_secs(60)).await;
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(2),
            "побудка потерялась: {waited:?}"
        );
        assert!(!pending.load(Ordering::Relaxed), "флаг побудки не снят");
    }

    /// Побудка из другой задачи будит уже ожидающий цикл, а не ждёт лимит.
    #[tokio::test]
    async fn wake_from_other_task_wakes_waiter() {
        let pending = Arc::new(AtomicBool::new(false));
        let flag = pending.clone();
        let started = Instant::now();
        let waiter = tokio::spawn(async move {
            wait_wake(&flag, Duration::from_secs(60)).await;
        });
        // Даём циклу встать в ожидание, затем ставим флаг.
        tokio::time::sleep(Duration::from_millis(300)).await;
        pending.store(true, Ordering::Relaxed);
        waiter.await.expect("цикл ожидания упал");
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(3),
            "флаг не разбудил цикл: {waited:?}"
        );
    }

    /// Без побудки ожидание честно длится весь лимит и не виснет дольше.
    #[tokio::test]
    async fn wait_returns_after_limit() {
        let pending = AtomicBool::new(false);
        let started = Instant::now();
        wait_wake(&pending, Duration::from_millis(120)).await;
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(100),
            "проснулись раньше: {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(2),
            "переждали лимит: {waited:?}"
        );
    }
}
