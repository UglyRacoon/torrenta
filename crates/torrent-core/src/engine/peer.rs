//! Peer wire protocol: сессия с одним пиром и получение метаданных
//! magnet-ссылки по BEP 9.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use super::torrent::Runtime;
use super::{rd, read_exact_timeout, EncryptionMode};
use crate::bencode::{self, Value};
use crate::metainfo::InfoHash;
use crate::mse;
use crate::wire::{Handshake, Message, HANDSHAKE_LEN};

/// Таймаут установки TCP-соединения.
///
/// Полуоткрытый SYN столько же живёт в conntrack роутера; 5 секунд — разумный
/// компромисс для медленного WAN и не копит тысячи записей.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Таймаут uTP-попытки (SYN + первый ответ пира).
const UTP_CONNECT_TIMEOUT: Duration = Duration::from_millis(2500);
/// Таймаут ожидания данных от пира.
/// Сколько ждём отправки сообщения, прежде чем признать пира нечитающим.
const SEND_TIMEOUT: Duration = Duration::from_secs(20);

const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Период служебных действий (запросы, keep-alive).
const TICK: Duration = Duration::from_millis(250);
/// Через сколько молчания отправляем keep-alive.
const KEEPALIVE: Duration = Duration::from_secs(100);
/// Максимальный размер сообщения, который мы готовы принять.
const MAX_MESSAGE: usize = 512 * 1024;
/// Локальный идентификатор ut_metadata в наших extended-сообщениях.
const OUR_UT_METADATA: u8 = 1;
/// Локальный идентификатор ut_pex в наших extended-сообщениях (BEP 11).
///
/// Пир шлёт нам PEX именно с этим номером: в присланных сообщениях `ext_id`
/// означает идентификатор из *нашего* handshake. Обратно мы обязаны писать
/// номер, который объявил сам пир, — он приходит в его `m`-словаре.
const OUR_UT_PEX: u8 = 2;
/// Как часто отправляем пиру дифф списка пиров.
const PEX_INTERVAL: Duration = Duration::from_secs(120);
/// Сколько адресов максимум отдаём в одном PEX-сообщении.
const PEX_MAX_ADDRESSES: usize = 20;
/// Предельный размер метаданных, который принимаем от пира.
const MAX_METADATA: usize = 8 * 1024 * 1024;
/// Размер куска метаданных по BEP 9.
const METADATA_PIECE: usize = 16 * 1024;
/// Сколько запросов метаданных держим в полёте.
const METADATA_INFLIGHT: usize = 32;

/// Состояние PEX в рамках одного соединения.
///
/// Списком пиров обмениваются только с теми, кто объявил `ut_pex`; дифф
/// считается от того, что мы этому пиру уже отдали, чтобы не повторяться.
struct PexSession {
    /// Адрес самого пира: свой собственный адрес ему не предлагаем.
    peer_addr: SocketAddr,
    /// Идентификатор `ut_pex` из handshake пира; `None` — PEX он не умеет.
    peer_id: Option<u8>,
    /// Адреса, отправленные пиру в прошлый раз.
    known: Vec<SocketAddr>,
    /// Когда отправляли дифф последний раз.
    last_sent: Instant,
    /// Первый дифф отправляем сразу после рукопожатия, не ожидая интервала.
    first: bool,
}

impl PexSession {
    fn new(peer_addr: SocketAddr) -> PexSession {
        PexSession {
            peer_addr,
            peer_id: None,
            known: Vec::new(),
            last_sent: Instant::now(),
            first: true,
        }
    }
}

pub(crate) struct MetadataFetch {
    pub(crate) info_hash: InfoHash,
    pub(crate) peer_id: [u8; 20],
    pub(crate) timeout: Duration,
}

// ---------------------------------------------------------------------------
// Подключение
// ---------------------------------------------------------------------------

/// Исходящее соединение с пиром из списка трекера.
///
/// При включённом прокси TCP-соединение открывается через него (SOCKS5 или
/// HTTP CONNECT): иначе пиры видели бы настоящий адрес клиента.
pub(crate) async fn connect(runtime: Arc<Runtime>, addr: SocketAddr) {
    let (mode, proxy, utp) = {
        let config = rd(&runtime.env.config);
        (
            config.encryption,
            config
                .proxy
                .as_deref()
                .and_then(|spec| crate::proxy::ProxyConfig::parse(spec).ok()),
            config.utp,
        )
    };
    if !matches!(mode, EncryptionMode::Disabled) {
        let Some(stream) = open_base(proxy.as_ref(), addr, utp, &runtime.env.utp_out).await else {
            runtime.candidate_failed(addr);
            return;
        };
        let info_hash = runtime.meta.info_hash;
        match mse::initiate(stream, &info_hash, mode.provide()).await {
            Ok(handshake) => {
                let result = run(runtime.clone(), addr, handshake.stream, None).await;
                if result.is_err() {
                    // Рукопожатие могло сорваться уже после TCP: слот обязан
                    // вернуться в кондуктор (иначе он утекает навсегда).
                    runtime.dial_finished(addr);
                }
                return;
            }
            Err(message) => {
                if mode.required() {
                    let _ = message;
                    runtime.candidate_failed(addr);
                    return;
                }
                // «Предпочитать шифрование»: пир мог не поддержать MSE —
                // открываем обычное соединение заново (первое уже испорчено
                // частичным рукопожатием).
            }
        }
    }
    let Some(stream) = open_base(proxy.as_ref(), addr, utp, &runtime.env.utp_out).await else {
        runtime.candidate_failed(addr);
        return;
    };
    if let Err(message) = run(runtime.clone(), addr, stream, None).await {
        let _ = message;
        runtime.dial_finished(addr);
    }
}

/// Транспорт пира: TCP или uTP. Остальной код работает с потоком одинаково.
trait PeerTransport: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> PeerTransport for T {}

/// Открывает соединение: сначала TCP, при неудаче — uTP (BEP 29).
///
/// Исключения:
/// * `ENETUNREACH`/`EHOSTUNREACH` — сеть/хост недоступны, uTP-фолбэк только
///   добавит ещё один висящий сокет и запись NAT, поэтому сразу назад;
/// * при настроенном прокси uTP не используется: UDP-туннеля через прокси нет,
///   прямое UDP-соединение обошло бы прокси и раскрыло бы адрес клиента.
async fn open_base(
    proxy: Option<&crate::proxy::ProxyConfig>,
    addr: SocketAddr,
    utp: bool,
    outbound: &crate::utp::OutboundUtp,
) -> Option<Box<dyn PeerTransport>> {
    let tcp_error = match open_stream(proxy, addr).await {
        Ok(stream) => return Some(Box::new(stream)),
        Err(err) => err,
    };
    if is_unreachable(&tcp_error) {
        return None;
    }
    if utp && proxy.is_none() {
        if let Ok(stream) = outbound.connect(addr, UTP_CONNECT_TIMEOUT).await {
            return Some(Box::new(stream));
        }
    }
    None
}

/// Ошибка означает «сеть или хост недоступны» (а не закрытый порт/таймаут).
fn is_unreachable(err: &std::io::Error) -> bool {
    let Some(code) = err.raw_os_error() else {
        return false;
    };
    #[cfg(windows)]
    {
        // WSAENETUNREACH / WSAEHOSTUNREACH.
        matches!(code, 10051 | 10065)
    }
    #[cfg(target_os = "linux")]
    {
        // ENETUNREACH / EHOSTUNREACH.
        matches!(code, 101 | 113)
    }
    #[cfg(target_os = "macos")]
    {
        matches!(code, 51 | 65)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = code;
        false
    }
}

/// Открывает TCP-соединение (напрямую или через прокси) с таймаутом.
async fn open_stream(
    proxy: Option<&crate::proxy::ProxyConfig>,
    addr: SocketAddr,
) -> std::io::Result<TcpStream> {
    let result = match proxy {
        Some(proxy) => {
            tokio::time::timeout(CONNECT_TIMEOUT, crate::proxy::connect(proxy, addr)).await
        }
        None => tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await,
    };
    match result {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "таймаут подключения",
        )),
    }
}

/// Входящее соединение: handshake уже прочитан при маршрутизации.
pub(crate) async fn accept<S>(runtime: Arc<Runtime>, addr: SocketAddr, stream: S, remote: Handshake)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let _ = run(runtime, addr, stream, Some(remote)).await;
}

async fn run<S>(
    runtime: Arc<Runtime>,
    addr: SocketAddr,
    stream: S,
    remote: Option<Handshake>,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let ours = Handshake::with_extensions(runtime.meta.info_hash, runtime.env.peer_id);
    writer
        .write_all(&ours.encode())
        .await
        .map_err(|err| format!("handshake: {err}"))?;
    let remote = match remote {
        Some(handshake) => handshake,
        None => {
            let mut buf = [0u8; HANDSHAKE_LEN];
            read_exact_timeout(&mut reader, &mut buf, CONNECT_TIMEOUT)
                .await
                .map_err(|err| format!("handshake: {err}"))?;
            Handshake::parse(&buf).map_err(|err| format!("handshake: {err}"))?
        }
    };
    if remote.info_hash != runtime.meta.info_hash {
        return Err("пир относится к другому торренту".to_string());
    }
    let Some(id) = runtime.register(addr) else {
        return Ok(());
    };
    runtime.set_client(id, crate::peerid::client_name(&remote.peer_id));
    let have = runtime.have_bitfield();
    if have.count() > 0 {
        send(&mut writer, &Message::Bitfield(have)).await?;
    }
    if remote.supports_extended() {
        let payload = our_extended_handshake(&runtime);
        send(&mut writer, &Message::Extended { ext_id: 0, payload }).await?;
    }

    // Чтение вынесено в отдельную задачу: `read_exact` не переживает
    // отмену, поэтому в `select!` сообщения приходят уже целиком.
    let (tx, mut messages) = mpsc::channel::<Result<Message, String>>(64);
    let reader_task = tokio::spawn(async move {
        loop {
            match read_message(&mut reader, READ_TIMEOUT).await {
                Ok(message) => {
                    if tx.send(Ok(message)).await.is_err() {
                        break;
                    }
                }
                Err(message) => {
                    let _ = tx.send(Err(message)).await;
                    break;
                }
            }
        }
    });

    let mut pex = PexSession::new(addr);
    let result = match remote.supports_extended() {
        true => session_loop(&runtime, id, &mut messages, &mut writer, true, &mut pex).await,
        false => session_loop(&runtime, id, &mut messages, &mut writer, false, &mut pex).await,
    };
    reader_task.abort();
    runtime.unregister(id);
    result
}

fn our_extended_handshake(runtime: &Runtime) -> Vec<u8> {
    let mut extensions = BTreeMap::new();
    extensions.insert(b"ut_metadata".to_vec(), Value::Int(OUR_UT_METADATA as i64));
    extensions.insert(b"ut_pex".to_vec(), Value::Int(OUR_UT_PEX as i64));
    let mut dict = BTreeMap::new();
    dict.insert(b"m".to_vec(), Value::Dict(extensions));
    dict.insert(
        b"metadata_size".to_vec(),
        Value::Int(runtime.meta.raw_info.len() as i64),
    );
    dict.insert(b"reqq".to_vec(), Value::Int(64));
    dict.insert(b"v".to_vec(), Value::string("Torrenta 1.0"));
    bencode::encode(&Value::Dict(dict))
}

// ---------------------------------------------------------------------------
// Цикл сессии
// ---------------------------------------------------------------------------

enum Ev {
    Message(Option<Result<Message, String>>),
    Have(Result<u32, RecvError>),
    Tick,
}

/// Исходящая сторона соединения: когда писали в последний раз и сказали ли
/// пиру `Interested`.
///
/// Оба поля меняются из одних и тех же мест — из обработчика сообщений и из
/// тика, поэтому живут вместе: иначе `handle_message` обрастает аргументами, а
/// «сказали `Interested`» и «записали в сокет» легко разъедутся.
struct Outgoing {
    last_write: Instant,
    interested: bool,
}

impl Outgoing {
    fn new() -> Outgoing {
        Outgoing {
            last_write: Instant::now(),
            interested: false,
        }
    }

    /// Отмечает успешную запись в сокет.
    fn wrote(&mut self) {
        self.last_write = Instant::now();
    }
}

async fn session_loop<W>(
    runtime: &Arc<Runtime>,
    id: u64,
    messages: &mut mpsc::Receiver<Result<Message, String>>,
    writer: &mut W,
    extended: bool,
    pex: &mut PexSession,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let mut have_rx = runtime.have_tx.subscribe();
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut out = Outgoing::new();

    loop {
        if runtime.stopping() || runtime.flags.paused() {
            return Ok(());
        }
        let event = tokio::select! {
            message = messages.recv() => Ev::Message(message),
            have = have_rx.recv() => Ev::Have(have),
            _ = ticker.tick() => Ev::Tick,
        };
        match event {
            Ev::Message(None) => return Ok(()),
            Ev::Message(Some(Err(message))) => return Err(message),
            Ev::Message(Some(Ok(Message::KeepAlive))) => {}
            Ev::Message(Some(Ok(message))) => {
                handle_message(runtime, id, writer, message, extended, &mut out, pex).await?;
            }
            Ev::Have(Ok(index)) => {
                send(writer, &Message::Have(index)).await?;
                out.wrote();
            }
            Ev::Have(Err(_)) => {}
            Ev::Tick => {
                tick(runtime, id, writer, &mut out).await?;
                send_pex(runtime, writer, pex, &mut out).await?;
            }
        }
    }
}

async fn handle_message<W>(
    runtime: &Arc<Runtime>,
    id: u64,
    writer: &mut W,
    message: Message,
    extended: bool,
    out: &mut Outgoing,
    pex: &mut PexSession,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    match message {
        Message::KeepAlive => {}
        Message::Choke => runtime.set_peer_choking(id, true),
        Message::Unchoke => {
            runtime.set_peer_choking(id, false);
            // Пир только что открыл нам поток — не ждём ближайшего тика:
            // говорим «интересно» и сразу же заполняем конвейер.
            if !out.interested && runtime.should_be_interested(id) {
                send(writer, &Message::Interested).await?;
                runtime.set_am_interested(id, true);
                out.interested = true;
                out.wrote();
            }
            pump_requests(runtime, id, writer, out).await?;
        }
        Message::Interested => {
            runtime.set_peer_interested(id, true);
        }
        Message::NotInterested => runtime.set_peer_interested(id, false),
        Message::Have(index) => runtime.on_have(id, index),
        Message::Bitfield(bitfield) => runtime.on_bitfield(id, bitfield),
        Message::Request {
            index,
            begin,
            length,
        } => {
            // Отказ в отдаче (кусок не скачан, пир не разблокирован) — не ошибка
            // протокола: запрос просто игнорируется, соединение остаётся живым.

            if !runtime.can_upload_now() {
                // Бюджета нет — запрос не отбрасываем и не душим пира, а
                // откладываем: он уйдёт, как только ведро пополнится (D10).
                runtime.defer_upload(id, index, begin, length);
            } else if let Ok(data) = runtime.upload(index, begin, length) {
                let sent = data.len();
                send(writer, &Message::Piece { index, begin, data }).await?;
                out.wrote();
                runtime.add_uploaded(id, sent);
            }
        }
        Message::Piece { index, begin, data } => {
            let ready = runtime.on_block(id, index, begin, data)?;
            if let Some((index, full)) = ready {
                if runtime.complete_piece(index, &full)? {
                    send(writer, &Message::Have(index)).await?;
                    out.wrote();
                }
            }
            // Освободившееся место в окне занимаем сразу, а не через тик:
            // конвейер не должен простаивать ни один RTT.
            pump_requests(runtime, id, writer, out).await?;
        }
        Message::Cancel { index, begin, .. } => runtime.on_cancel(id, index, begin),
        Message::Port(_) => {}
        Message::Extended { ext_id, payload } => {
            if !extended {
                return Ok(());
            }
            match ext_id {
                0 => {
                    // Приветствие пира: запоминаем, под каким номером он ждёт PEX.
                    if let Some(id) = extension_id(&payload, b"ut_pex") {
                        pex.peer_id = Some(id);
                    }
                }
                OUR_UT_METADATA => {
                    // Пир также мог объявить ut_metadata другим номером, но
                    // запросы он шлёт по нашему — отдельное сопоставление не нужно.
                    serve_metadata(runtime, writer, &payload).await?;
                    out.wrote();
                }
                OUR_UT_PEX => on_pex(runtime, &payload),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Отвечает на запрос метаданных по BEP 9.
async fn serve_metadata<W: AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    writer: &mut W,
    payload: &[u8],
) -> Result<(), String> {
    let (value, _) = match bencode::decode(payload) {
        Ok(parsed) => parsed,
        Err(_) => return Ok(()),
    };
    let Some(dict) = value.as_dict() else {
        return Ok(());
    };
    if dict.get(b"msg_type".as_slice()).and_then(Value::as_int) != Some(0) {
        return Ok(());
    }
    let Some(index) = dict.get(b"piece".as_slice()).and_then(Value::as_int) else {
        return Ok(());
    };
    let raw = &runtime.meta.raw_info;
    let start = match usize::try_from(index) {
        Ok(index) => index.saturating_mul(METADATA_PIECE),
        Err(_) => return Ok(()),
    };
    if start >= raw.len() {
        return Ok(());
    }
    let end = (start + METADATA_PIECE).min(raw.len());
    let mut header = BTreeMap::new();
    header.insert(b"msg_type".to_vec(), Value::Int(1));
    header.insert(b"piece".to_vec(), Value::Int(index));
    header.insert(b"total_size".to_vec(), Value::Int(raw.len() as i64));
    let mut body = bencode::encode(&Value::Dict(header));
    body.extend_from_slice(&raw[start..end]);
    send(
        writer,
        &Message::Extended {
            ext_id: OUR_UT_METADATA,
            payload: body,
        },
    )
    .await
}

/// Достаёт из extended-handshake пира номер, под которым он ждёт расширение.
fn extension_id(payload: &[u8], name: &[u8]) -> Option<u8> {
    let (value, _) = bencode::decode(payload).ok()?;
    let dict = value.as_dict()?;
    let extensions = dict.get(b"m".as_slice())?.as_dict()?;
    let id = extensions.get(name)?.as_int()?;
    u8::try_from(id).ok().filter(|id| *id != 0)
}

/// Принимает список пиров от пира (BEP 11) и ставит новые адреса в очередь.
///
/// Отброшенные адреса (`dropped`) игнорируем: у нас свой учёт мёртвых пиров,
/// и чужое мнение о них не должно выкидывать рабочие соединения.
fn on_pex(runtime: &Arc<Runtime>, payload: &[u8]) {
    let Ok(message) = crate::pex::PexMessage::decode(payload) else {
        return;
    };
    let peers: Vec<crate::tracker::PeerAddr> = message
        .added
        .into_iter()
        .map(|addr| crate::tracker::PeerAddr {
            ip: addr.ip(),
            port: addr.port(),
        })
        .collect();
    if !peers.is_empty() {
        runtime.add_candidates(peers);
    }
}

/// Отправляет пиру дифф списка известных нам адресов.
async fn send_pex<W>(
    runtime: &Arc<Runtime>,
    writer: &mut W,
    pex: &mut PexSession,
    out: &mut Outgoing,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let Some(peer_id) = pex.peer_id else {
        return Ok(());
    };
    if !pex.first && pex.last_sent.elapsed() < PEX_INTERVAL {
        return Ok(());
    }
    pex.first = false;
    pex.last_sent = Instant::now();
    let fresh = runtime.pex_candidates(pex.peer_addr, PEX_MAX_ADDRESSES);
    // Устаревшими считаем то, что пир уже видел от нас, а сейчас недоступно.
    let dropped: Vec<SocketAddr> = pex
        .known
        .iter()
        .copied()
        .filter(|addr| !fresh.contains(addr))
        .collect();
    let message = crate::pex::PexMessage::diff(&pex.known, &fresh, &dropped);
    if message.added.is_empty() && message.dropped.is_empty() {
        return Ok(());
    }
    send(
        writer,
        &Message::Extended {
            ext_id: peer_id,
            payload: message.encode(),
        },
    )
    .await?;
    out.wrote();
    // Следующий дифф считаем от того, что пир теперь знает: что осталось
    // актуальным из прошлой отправки плюс новые адреса.
    let mut known: Vec<SocketAddr> = pex
        .known
        .iter()
        .copied()
        .filter(|addr| fresh.contains(addr))
        .collect();
    for addr in message.added {
        if !known.contains(&addr) {
            known.push(addr);
        }
    }
    known.truncate(PEX_MAX_ADDRESSES);
    pex.known = known;
    Ok(())
}

/// Периодические действия: интерес, отдача, запросы блоков, keep-alive.
async fn tick<W: AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    id: u64,
    writer: &mut W,
    out: &mut Outgoing,
) -> Result<(), String> {
    let complete = runtime.is_complete();
    if complete {
        if out.interested {
            send(writer, &Message::NotInterested).await?;
            runtime.set_am_interested(id, false);
            out.interested = false;
            out.wrote();
        }
    } else if !out.interested && runtime.should_be_interested(id) {
        send(writer, &Message::Interested).await?;
        runtime.set_am_interested(id, true);
        out.interested = true;
        out.wrote();
    }

    // Отдача по tit-for-tat. Пока мы явно не сказали `Unchoke`, пир не имеет
    // права просить у нас блоки, и для него мы — бесполезный собеседник:
    // именно поэтому наш клиент раньше отдавал ноль и получал худшую очередь.

    // Разчокиваем только когда в ведре отдачи есть место: иначе пир начнёт
    // просить блоки, получит молчание и будет повторять запросы.
    if runtime.should_unchoke(id) && runtime.can_upload_now() {
        send(writer, &Message::Unchoke).await?;
        runtime.set_am_choking(id, false);
        out.wrote();
    } else if runtime.should_choke(id) {
        send(writer, &Message::Choke).await?;
        runtime.set_am_choking(id, true);
        out.wrote();
    }

    // Отложенные из-за лимита запросы: отдаём, пока есть бюджет.
    while let Some((index, begin, length)) = runtime.next_pending_upload(id) {
        match runtime.upload(index, begin, length) {
            Ok(data) => {
                let sent = data.len();
                send(writer, &Message::Piece { index, begin, data }).await?;
                out.wrote();
                runtime.add_uploaded(id, sent);
            }
            Err(_) => break,
        }
    }

    if !pump_requests(runtime, id, writer, out).await? && out.last_write.elapsed() >= KEEPALIVE {
        send(writer, &Message::KeepAlive).await?;
        out.wrote();
    }
    Ok(())
}

/// Заполняет конвейер запросов, пока не выбрано окно пира.
///
/// Вызывается не только по тику (раз в 250 мс), но и сразу после прихода блока
/// и после `Unchoke`. Раньше запросы выдавались исключительно по тику, и потолок
/// выходил жёстким: 32 запроса по 16 КБ каждые 250 мс ≈ 2 МБ/с на соединение,
/// сколько бы ни было свободно в канале. Возвращает `true`, если что-то ушло.
async fn pump_requests<W: AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    id: u64,
    writer: &mut W,
    out: &mut Outgoing,
) -> Result<bool, String> {
    let window = runtime.peer_window(id);
    if window == 0 {
        return Ok(false);
    }
    let budget = runtime.download_budget(window);
    let requests = runtime.next_requests(id, budget);
    if requests.is_empty() {
        return Ok(false);
    }
    for request in requests {
        send(
            writer,
            &Message::Request {
                index: request.index,
                begin: request.begin,
                length: request.length,
            },
        )
        .await?;
    }
    out.wrote();
    Ok(true)
}

/// Отправляет сообщение и сбрасывает буфер.
async fn send<W: AsyncWrite + Unpin>(writer: &mut W, message: &Message) -> Result<(), String> {
    // Пишущий, но не читающий пир не должен вешать сессию навсегда и держать
    // слот: запись ограничена по времени (D19).
    let encoded = message.encode();
    tokio::time::timeout(SEND_TIMEOUT, writer.write_all(&encoded))
        .await
        .map_err(|_| "запись: таймаут отправки (пир не читает)".to_string())?
        .map_err(|err| format!("запись: {err}"))
}

async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut R,
    timeout: Duration,
) -> Result<Message, String> {
    let mut head = [0u8; 4];
    read_exact_timeout(reader, &mut head, timeout)
        .await
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::UnexpectedEof => "пир закрыл соединение".to_string(),
            _ => format!("чтение: {err}"),
        })?;
    let length = u32::from_be_bytes(head) as usize;
    if length > MAX_MESSAGE {
        return Err("слишком большое сообщение".to_string());
    }
    if length == 0 {
        return Ok(Message::KeepAlive);
    }
    let mut payload = vec![0u8; length];
    read_exact_timeout(reader, &mut payload, timeout)
        .await
        .map_err(|err| format!("чтение: {err}"))?;
    crate::wire::decode(&payload).map_err(|err| err.to_string())
}

// ---------------------------------------------------------------------------
// Метаданные magnet-ссылки (BEP 9/10)
// ---------------------------------------------------------------------------

/// Скачивает info-словарь у пира и проверяет его SHA-1.
pub(crate) async fn fetch_metadata(
    fetch: &MetadataFetch,
    addr: SocketAddr,
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + fetch.timeout;
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| "таймаут подключения".to_string())?
        .map_err(|err| format!("соединение: {err}"))?;
    let _ = stream.set_nodelay(true);
    let (mut reader, mut writer) = stream.into_split();
    let ours = Handshake::with_extensions(fetch.info_hash, fetch.peer_id);
    writer
        .write_all(&ours.encode())
        .await
        .map_err(|err| format!("handshake: {err}"))?;
    let mut buf = [0u8; HANDSHAKE_LEN];
    read_exact_timeout(&mut reader, &mut buf, remaining(deadline)?)
        .await
        .map_err(|err| format!("handshake: {err}"))?;
    let remote = Handshake::parse(&buf).map_err(|err| format!("handshake: {err}"))?;
    if remote.info_hash != fetch.info_hash {
        return Err("пир относится к другому торренту".to_string());
    }
    if !remote.supports_extended() {
        return Err("пир не поддерживает расширения".to_string());
    }

    let mut extensions = BTreeMap::new();
    extensions.insert(b"ut_metadata".to_vec(), Value::Int(OUR_UT_METADATA as i64));
    let mut hello = BTreeMap::new();
    hello.insert(b"m".to_vec(), Value::Dict(extensions));
    hello.insert(b"v".to_vec(), Value::string("Torrenta 1.0"));
    writer
        .write_all(
            &Message::Extended {
                ext_id: 0,
                payload: bencode::encode(&Value::Dict(hello)),
            }
            .encode(),
        )
        .await
        .map_err(|err| format!("запись: {err}"))?;

    // Ждём расширенный handshake пира: он сообщает свой id ut_metadata
    // и размер info-словаря.
    let (their_ut, size) = loop {
        let message = read_message(&mut reader, remaining(deadline)?).await?;
        let Message::Extended { ext_id: 0, payload } = message else {
            continue;
        };
        let (value, _) = bencode::decode(&payload).map_err(|err| format!("bencode: {err}"))?;
        let dict = value
            .as_dict()
            .ok_or_else(|| "некорректный extended handshake".to_string())?;
        let size = dict
            .get(b"metadata_size".as_slice())
            .and_then(Value::as_int)
            .unwrap_or(0);
        let their_ut = dict
            .get(b"m".as_slice())
            .and_then(Value::as_dict)
            .and_then(|m| m.get(b"ut_metadata".as_slice()))
            .and_then(Value::as_int)
            .unwrap_or(0);
        if size <= 0 || size as usize > MAX_METADATA || their_ut <= 0 {
            return Err("пир не может отдать метаданные".to_string());
        }
        break (their_ut as u8, size as usize);
    };

    let count = size.div_ceil(METADATA_PIECE);
    let mut data = vec![0u8; size];
    let mut got = vec![false; count];
    let mut wanted = 0usize;
    let mut received = 0usize;
    let mut outstanding = 0usize;

    // Первичная порция запросов.
    while outstanding < METADATA_INFLIGHT && wanted < count {
        request_metadata(&mut writer, their_ut, wanted).await?;
        wanted += 1;
        outstanding += 1;
    }

    while received < count {
        let message = read_message(&mut reader, remaining(deadline)?).await?;
        let Message::Extended { ext_id, payload } = message else {
            continue;
        };
        if ext_id != OUR_UT_METADATA {
            continue;
        }
        let (value, consumed) =
            bencode::decode(&payload).map_err(|err| format!("bencode: {err}"))?;
        let Some(dict) = value.as_dict() else {
            continue;
        };
        match dict.get(b"msg_type".as_slice()).and_then(Value::as_int) {
            Some(1) => {}
            Some(2) => return Err("пир отверг запрос метаданных".to_string()),
            _ => continue,
        }
        let Some(index) = dict.get(b"piece".as_slice()).and_then(Value::as_int) else {
            continue;
        };
        let Ok(index) = usize::try_from(index) else {
            return Err("некорректный номер куска метаданных".to_string());
        };
        if index >= count || got[index] {
            continue;
        }
        let body = &payload[consumed.min(payload.len())..];
        let start = index * METADATA_PIECE;
        let expected = METADATA_PIECE.min(size - start);
        if body.len() != expected {
            return Err("некорректная длина куска метаданных".to_string());
        }
        data[start..start + expected].copy_from_slice(body);
        got[index] = true;
        received += 1;
        outstanding = outstanding.saturating_sub(1);
        while outstanding < METADATA_INFLIGHT && wanted < count {
            request_metadata(&mut writer, their_ut, wanted).await?;
            wanted += 1;
            outstanding += 1;
        }
    }

    let mut hasher = Sha1::new();
    hasher.update(&data);
    let digest = hasher.finalize();
    if digest.as_slice() != fetch.info_hash.as_bytes().as_slice() {
        return Err("метаданные не совпали с info-hash".to_string());
    }
    Ok(data)
}

async fn request_metadata<W: AsyncWrite + Unpin>(
    writer: &mut W,
    their_ut: u8,
    index: usize,
) -> Result<(), String> {
    let mut dict = BTreeMap::new();
    dict.insert(b"msg_type".to_vec(), Value::Int(0));
    dict.insert(b"piece".to_vec(), Value::Int(index as i64));
    writer
        .write_all(
            &Message::Extended {
                ext_id: their_ut,
                payload: bencode::encode(&Value::Dict(dict)),
            }
            .encode(),
        )
        .await
        .map_err(|err| format!("запись: {err}"))
}

fn remaining(deadline: Instant) -> Result<Duration, String> {
    let now = Instant::now();
    if now >= deadline {
        return Err("таймаут обмена метаданными".to_string());
    }
    Ok(deadline - now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn proxy_configured_disables_utp_fallback_bypass() {
        // Прокси-порт закрыт, а uTP-пир доступен напрямую. При настроенном
        // прокси движок не должен обходить его прямым UDP-подключением.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("порт прокси");
        let proxy_addr = listener.local_addr().expect("адрес прокси");
        drop(listener);
        let proxy = crate::proxy::ProxyConfig::parse(&format!("http://{proxy_addr}"))
            .expect("прокси-спецификация");
        let (utp_addr, _incoming) =
            crate::utp::UtpListener::start("127.0.0.1:0".parse().expect("loopback"))
                .await
                .expect("uTP-слушатель");
        let outbound = crate::utp::OutboundUtp::default();

        let opened = open_base(Some(&proxy), utp_addr, true, &outbound).await;
        assert!(opened.is_none(), "через закрытый прокси соединения нет");
        assert!(
            outbound
                .local_addr()
                .await
                .expect("проверка сокета")
                .is_none(),
            "uTP-сокет не должен создаваться в обход прокси"
        );
    }

    #[tokio::test]
    async fn network_unreachable_skips_utp_fallback() {
        // Сырой код ENETUNREACH/EHOSTUNREACH классифицируется как
        // недоступность сети — без второго висящего сокета uTP.
        #[cfg(windows)]
        let code = 10051;
        #[cfg(target_os = "linux")]
        let code = 101;
        #[cfg(target_os = "macos")]
        let code = 51;
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let code = -1;
        if code > 0 {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(is_unreachable(&err));
        }
        let refused = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        assert!(
            !is_unreachable(&refused),
            "закрытый порт — не недоступность сети"
        );
    }
}
