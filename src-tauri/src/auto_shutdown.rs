//! Автовыключение компьютера после завершения всех загрузок.
//!
//! Модуль разделён на две части:
//! * чистые функции (условие запуска, список блокирующих загрузок, аргументы
//!   `shutdown.exe`, отсчёт) — их проверяют юнит-тесты, и они никогда ничего не
//!   запускают;
//! * [`AutoShutdown`] — маленькое разделяемое состояние обратного отсчёта,
//!   которое дёргают наблюдатель (в `lib.rs`) и команды.
//!
//! Выключение разрешается только когда все начатые загрузки действительно
//! завершены (данные нужных файлов на диске). Незавершённые торренты в любом
//! состоянии — включая паузу, очередь и ошибку — блокируют выключение и
//! показываются в интерфейсе с причиной. Завершённые раздачи, остановленные
//! лимитом ratio/времени или очередью раздач, не мешают.
//!
//! Системный таймер Windows (`shutdown.exe /s /f /t 60`) взводится один раз,
//! код возврата проверяется, а UI получает обратный отсчёт раз в секунду.

use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use torrent_core::{TorrentSnapshot, TorrentState};

/// Событие обратного отсчёта (payload — [`AutoShutdownEvent`]).
pub const AUTO_SHUTDOWN_EVENT: &str = "engine://auto-shutdown";
/// Задержка системного таймера — она же стартовое значение обратного отсчёта.
pub const SHUTDOWN_DELAY_SECS: u32 = 60;
/// Комментарий, который Windows показывает в диалоге завершения работы.
pub const SHUTDOWN_MESSAGE: &str = "Torrenta: все загрузки завершены";
/// Шаг обратного отсчёта в интерфейсе: раз в секунду значение уменьшается на единицу.
pub const COUNTDOWN_INTERVAL: Duration = Duration::from_secs(1);
/// Пауза между повторными попытками взвести таймер после ошибки запуска.
pub const ARM_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Исполняемый файл системного выключения (Windows).
const SHUTDOWN_EXE: &str = "shutdown.exe";

/// Одна загрузка, которая мешает выключению.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutoShutdownBlocker {
    /// Идентификатор торрента в движке.
    pub id: u64,
    /// Название торрента.
    pub name: String,
    /// Почему загрузка ещё не завершена (короткая строка для UI).
    pub reason: String,
}

/// Состояние автовыключения для фронтенда (snake_case в JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutoShutdownDto {
    /// Включена ли настройка «выключить ПК после загрузок».
    pub enabled: bool,
    /// Сколько секунд осталось до выключения (`None` — отсчёт не идёт).
    pub pending_seconds: Option<u32>,
    /// Незавершённые загрузки, из-за которых выключение ещё не начато.
    pub blockers: Vec<AutoShutdownBlocker>,
    /// Последняя ошибка запуска `shutdown.exe` (показывается в интерфейсе).
    pub error: Option<String>,
}

/// Payload события [`AUTO_SHUTDOWN_EVENT`].
///
/// Содержит полное состояние, а не только остаток: интерфейс заменяет им
/// `AutoShutdownState` целиком, поэтому `enabled` обязан приходить в каждом
/// событии (иначе переключатель визуально гас после первого же тика).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutoShutdownEvent {
    /// Включена ли настройка на момент события.
    pub enabled: bool,
    /// Сколько секунд осталось; `None` — отсчёт не идёт.
    pub pending_seconds: Option<u32>,
    /// Что именно ещё мешает выключению.
    pub blockers: Vec<AutoShutdownBlocker>,
    /// Последняя ошибка системной команды, если была.
    pub error: Option<String>,
}

impl AutoShutdownEvent {
    /// Событие отмены (`pending_seconds: null`).
    pub const fn cancelled() -> Self {
        Self {
            enabled: false,
            pending_seconds: None,
            blockers: Vec::new(),
            error: None,
        }
    }
}

/// Результат проверки условия автовыключения.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoShutdownDecision {
    /// Можно ли взводить таймер (настройка включена, есть завершённая загрузка
    /// и ни одна незавершённая не мешает).
    pub ready: bool,
    /// Незавершённые загрузки с причиной.
    pub blockers: Vec<AutoShutdownBlocker>,
}

/// Завершены ли данные, которые нужно было скачать.
///
/// Состояния `Seeding`/`Completed` сами по себе означают готовность, даже если
/// все файлы исключены из выбора. Для остальных состояний (`Paused`, `Queued`,
/// `Error`) ориентируемся на остаток: завершённая раздача, которую остановил
/// лимит раздачи или очередь раздач, не должна блокировать выключение.
fn data_complete(torrent: &TorrentSnapshot) -> bool {
    matches!(
        torrent.state,
        TorrentState::Completed | TorrentState::Seeding
    ) || (torrent.remaining_bytes == 0 && (torrent.wanted_bytes > 0 || torrent.total_bytes > 0))
}

/// Есть ли в списке хотя бы одна реально завершённая загрузка.
fn has_finished(torrent: &TorrentSnapshot) -> bool {
    matches!(
        torrent.state,
        TorrentState::Completed | TorrentState::Seeding
    ) || (data_complete(torrent) && torrent.wanted_bytes > 0)
}

/// Мешает ли торрент выключению.
fn blocks_shutdown(torrent: &TorrentSnapshot) -> bool {
    !data_complete(torrent)
}

/// Короткая причина, почему загрузка ещё не завершена.
fn blocker_reason(torrent: &TorrentSnapshot) -> String {
    match torrent.state {
        TorrentState::Checking => "идёт проверка файлов".to_string(),
        TorrentState::Metadata => "ожидание метаданных".to_string(),
        TorrentState::Queued => "ожидает своей очереди".to_string(),
        TorrentState::Downloading => {
            let percent = (torrent.progress.clamp(0.0, 1.0) * 100.0).round() as u32;
            format!("загрузка {percent}%")
        }
        TorrentState::Paused => "загрузка на паузе".to_string(),
        TorrentState::Error => {
            let reason = torrent
                .error
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .unwrap_or("ошибка загрузки");
            let short: String = reason.chars().take(120).collect();
            format!("ошибка: {short}")
        }
        TorrentState::Completed | TorrentState::Seeding => "загрузка завершена".to_string(),
    }
}

/// Проверяет условие автовыключения и собирает список блокирующих загрузок.
///
/// Строгая политика: выключать только когда все начатые загрузки реально
/// завершены. Завершённые раздачи в паузе/очереди/по лимиту раздачи не
/// блокируют; незавершённые — блокируют в любом состоянии.
pub fn evaluate(enabled: bool, torrents: &[TorrentSnapshot]) -> AutoShutdownDecision {
    let mut blockers = Vec::new();
    let mut finished = false;
    for torrent in torrents {
        if has_finished(torrent) {
            finished = true;
        }
        if blocks_shutdown(torrent) {
            blockers.push(AutoShutdownBlocker {
                id: torrent.id,
                name: torrent.name.clone(),
                reason: blocker_reason(torrent),
            });
        }
    }
    AutoShutdownDecision {
        ready: enabled && finished && blockers.is_empty(),
        blockers,
    }
}

/// Условие выключения: настройка включена, есть завершённая загрузка и нет
/// ни одной незавершённой.
pub fn should_shutdown(enabled: bool, torrents: &[TorrentSnapshot]) -> bool {
    evaluate(enabled, torrents).ready
}

/// Аргументы запуска системного таймера: `/s /f /t <delay> /c <message>`.
///
/// `/f` закрывает зависшие приложения, иначе Windows может остановиться на
/// экране «Приложения не дают завершить работу» и не выключить ПК.
/// Вынесено отдельной функцией, чтобы тест проверял ровно то, что уйдёт в
/// `shutdown.exe`, и никогда не запускал его сам.
pub fn shutdown_args(delay_secs: u32) -> Vec<String> {
    vec![
        "/s".to_string(),
        "/f".to_string(),
        "/t".to_string(),
        delay_secs.to_string(),
        "/c".to_string(),
        SHUTDOWN_MESSAGE.to_string(),
    ]
}

/// Аргументы отмены системного таймера: `/a`.
pub fn abort_args() -> Vec<String> {
    vec!["/a".to_string()]
}

/// Запускает `shutdown.exe` с аргументами и дожидается его завершения.
///
/// Процесс короткоживущий (команда только планирует/отменяет выключение), но
/// код возврата важен: `spawn` успешен даже если `shutdown.exe` сразу вышел с
/// ошибкой, и тогда ПК молча не выключится. Вызывается из блокирующего пула
/// наблюдателя, а не из рабочих потоков интерфейса.
fn run_shutdown(args: &[String]) -> Result<(), String> {
    let output = Command::new(SHUTDOWN_EXE)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|err| format!("не удалось запустить {SHUTDOWN_EXE}: {err}"))?;
    if output.success() {
        Ok(())
    } else {
        let code = output
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "неизвестен".to_string());
        Err(format!("{SHUTDOWN_EXE} завершился с ошибкой (код {code})"))
    }
}

/// Взводит системный таймер выключения (60 с).
///
/// Никогда не вызывается из тестов: только из наблюдателя и команд.
pub fn schedule_system_shutdown() -> Result<(), String> {
    run_shutdown(&shutdown_args(SHUTDOWN_DELAY_SECS))
}

/// Снимает системный таймер выключения (`shutdown.exe /a`).
pub fn cancel_system_shutdown() -> Result<(), String> {
    run_shutdown(&abort_args())
}

/// Внутреннее состояние обратного отсчёта (под мьютексом).
#[derive(Debug, Default)]
struct Runtime {
    /// Остаток в секундах; `None` — отсчёт не идёт.
    pending_seconds: Option<u32>,
    /// Системный таймер взведён (иначе отменять нечего).
    scheduled: bool,
    /// Сессия из `session.json` уже восстановлена: до этого момента автовыключение
    /// не должно срабатывать на неполном списке торрентов.
    restore_complete: bool,
    /// После восстановления сессии уже виделась незавершённая загрузка.
    saw_unfinished: bool,
    /// Пользователь явно включил настройку — можно взводить даже если всё уже
    /// было завершено на момент включения.
    explicit_request: bool,
    /// Последняя ошибка запуска/отмены системной команды.
    error: Option<String>,
}

/// Разделяемое состояние автовыключения (живёт в `AppEngine`).
#[derive(Debug, Default)]
pub struct AutoShutdown {
    runtime: Mutex<Runtime>,
}

impl AutoShutdown {
    /// Новое состояние: настройка выключена, таймер не взведён.
    pub fn new() -> Self {
        Self::default()
    }

    /// Блокировка, устойчивая к «отравлению»: паники на рабочих путях нет.
    fn lock(&self) -> std::sync::MutexGuard<'_, Runtime> {
        match self.runtime.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Остаток обратного отсчёта в секундах.
    pub fn pending_seconds(&self) -> Option<u32> {
        self.lock().pending_seconds
    }

    /// Взведён ли системный таймер (нужно, чтобы не звать `/a` зря).
    pub fn is_scheduled(&self) -> bool {
        self.lock().scheduled
    }

    /// Последняя ошибка системной команды.
    pub fn error(&self) -> Option<String> {
        self.lock().error.clone()
    }

    /// Завершено ли восстановление сессии.
    pub fn restore_complete(&self) -> bool {
        self.lock().restore_complete
    }

    /// Отмечает, что восстановление сессии закончилось.
    ///
    /// `saw_unfinished` сбрасывается: если на старте всё уже завершено, таймер
    /// сам не взведётся — только после новой загрузки или явного включения.
    pub fn mark_restore_complete(&self) {
        let mut runtime = self.lock();
        runtime.restore_complete = true;
        runtime.saw_unfinished = false;
    }

    /// Запоминает, что после восстановления виделась незавершённая загрузка.
    pub fn note_unfinished(&self) {
        let mut runtime = self.lock();
        if runtime.restore_complete {
            runtime.saw_unfinished = true;
        }
    }

    /// Пользователь явно включил автовыключение.
    pub fn request_arm(&self) {
        self.lock().explicit_request = true;
    }

    /// Можно ли сейчас взводить таймер (одноразовый пропуск).
    ///
    /// Разрешение есть при явном включении пользователем или если после
    /// восстановления сессии наблюдалась незавершённая загрузка, которая теперь
    /// завершилась. При старте с уже завершёнными торрентами разрешения нет.
    pub fn take_permission(&self) -> bool {
        let mut runtime = self.lock();
        if runtime.explicit_request {
            runtime.explicit_request = false;
            return true;
        }
        if runtime.restore_complete && runtime.saw_unfinished {
            runtime.saw_unfinished = false;
            return true;
        }
        false
    }

    /// Сбрасывает выданные разрешения (пользователь выключил настройку).
    pub fn clear_permission(&self) {
        let mut runtime = self.lock();
        runtime.explicit_request = false;
        runtime.saw_unfinished = false;
    }

    /// Запоминает ошибку системной команды.
    pub fn set_error(&self, message: impl Into<String>) {
        self.lock().error = Some(message.into());
    }

    /// Очищает ошибку системной команды.
    pub fn clear_error(&self) {
        self.lock().error = None;
    }

    /// Начинает отсчёт после успешного взвода системного таймера.
    ///
    /// Возвращает стартовое значение — его же отправляют фронтенду.
    pub fn begin(&self) -> u32 {
        let mut runtime = self.lock();
        runtime.scheduled = true;
        runtime.pending_seconds = Some(SHUTDOWN_DELAY_SECS);
        runtime.explicit_request = false;
        runtime.saw_unfinished = false;
        runtime.error = None;
        SHUTDOWN_DELAY_SECS
    }

    /// Уменьшает отсчёт на секунду: `Some(0)` — последний тик.
    ///
    /// `None` означает, что отсчёт уже идёт вне этого состояния (или завершён)
    /// и отправлять событие не нужно.
    pub fn tick(&self) -> Option<u32> {
        let mut runtime = self.lock();
        let current = runtime.pending_seconds?;
        if current == 0 {
            return None;
        }
        let next = current - 1;
        runtime.pending_seconds = Some(next);
        Some(next)
    }

    /// Сбрасывает отсчёт; `true` — до сброса таймер был взведён.
    pub fn reset(&self) -> bool {
        let mut runtime = self.lock();
        let was_active = runtime.scheduled || runtime.pending_seconds.is_some();
        runtime.scheduled = false;
        runtime.pending_seconds = None;
        was_active
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torrent_core::{FileView, TorrentSnapshot};

    /// Снимок торрента с заданными состоянием и остатком.
    fn snapshot(state: TorrentState) -> TorrentSnapshot {
        snapshot_with(state, 1024, 0, 1.0)
    }

    fn snapshot_with(
        state: TorrentState,
        wanted_bytes: u64,
        remaining_bytes: u64,
        progress: f64,
    ) -> TorrentSnapshot {
        TorrentSnapshot {
            id: 1,
            content_layout: torrent_core::ContentLayout::Original,
            name: "torrent".to_string(),
            info_hash: "0123456789abcdef".to_string(),
            state,
            error: None,
            total_bytes: 1024,
            downloaded_bytes: 1024,
            uploaded_bytes: 0,
            progress,
            piece_count: 1,
            piece_length: 1024,
            pieces_have: 1,
            peers_connected: 0,
            peers_known: 0,
            down_rate: 0.0,
            up_rate: 0.0,
            eta_seconds: None,
            seed_ratio: Some(0.0),
            seed_limit_reached: false,
            wanted_bytes,
            remaining_bytes,
            swarm_seeds: 0,
            swarm_leechers: 0,
            down_limit_kib: 0,
            up_limit_kib: 0,
            save_path: "C:\\Torrents".to_string(),
            added_at: 0,
            files: vec![FileView {
                path: "file.bin".to_string(),
                length: 1024,
                downloaded: 1024,
                selected: true,
                priority: torrent_core::FilePriority::Normal,
            }],
            trackers: Vec::new(),
            tracker_status: Vec::new(),
            peers: Vec::new(),
            sequential: false,
        }
    }

    #[test]
    fn incomplete_torrents_block_shutdown_in_every_state() {
        let cases = [
            TorrentState::Queued,
            TorrentState::Metadata,
            TorrentState::Downloading,
            TorrentState::Checking,
            TorrentState::Paused,
            TorrentState::Error,
        ];
        for state in cases {
            let torrent = snapshot_with(state, 1024, 1024, 0.0);
            assert!(
                blocks_shutdown(&torrent),
                "незавершённый {state:?} должен блокировать выключение"
            );
            assert!(!should_shutdown(
                true,
                &[snapshot(TorrentState::Completed), torrent]
            ));
        }
    }

    #[test]
    fn completed_data_does_not_block_even_if_paused_or_queued() {
        // Завершённая раздача на паузе (например, сработал лимит ratio/времени)
        // или в очереди раздач не должна держать ПК включённым.
        for state in [
            TorrentState::Paused,
            TorrentState::Queued,
            TorrentState::Error,
            TorrentState::Completed,
            TorrentState::Seeding,
        ] {
            let torrent = snapshot_with(state, 1024, 0, 1.0);
            assert!(
                !blocks_shutdown(&torrent),
                "завершённый {state:?} не должен блокировать выключение"
            );
            assert!(should_shutdown(true, &[torrent]), "{state:?}");
        }
    }

    #[test]
    fn error_with_unfinished_data_blocks_shutdown() {
        let mut torrent = snapshot_with(TorrentState::Error, 1024, 512, 0.5);
        torrent.error = Some("трекер недоступен".to_string());
        let decision = evaluate(true, &[snapshot(TorrentState::Completed), torrent]);
        assert!(!decision.ready);
        assert_eq!(decision.blockers.len(), 1);
        assert_eq!(decision.blockers[0].id, 1);
        assert!(decision.blockers[0].reason.contains("трекер недоступен"));
    }

    #[test]
    fn shutdown_needs_enabled_setting() {
        let done = [snapshot(TorrentState::Completed)];
        assert!(should_shutdown(true, &done));
        assert!(!should_shutdown(false, &done));

        let seeding = [snapshot(TorrentState::Seeding)];
        assert!(should_shutdown(true, &seeding));
        assert!(!should_shutdown(false, &seeding));
    }

    #[test]
    fn shutdown_needs_at_least_one_finished_torrent() {
        assert!(!should_shutdown(true, &[]));
        // Одни Paused/Error без завершённых данных: выключать нечего.
        let paused = snapshot_with(TorrentState::Paused, 1024, 1024, 0.0);
        let error = snapshot_with(TorrentState::Error, 1024, 1024, 0.0);
        assert!(!should_shutdown(true, &[paused]));
        assert!(!should_shutdown(true, &[error]));
        // Файлы все исключены из выбора: завершённой загрузки нет, но и
        // блокировать нечего.
        let skipped = snapshot_with(TorrentState::Paused, 0, 0, 0.0);
        assert!(!blocks_shutdown(&skipped));
        assert!(!should_shutdown(true, &[skipped]));
    }

    #[test]
    fn blockers_report_reasons() {
        let mut downloading = snapshot_with(TorrentState::Downloading, 1024, 512, 0.5);
        downloading.id = 7;
        downloading.name = "Фильм".to_string();
        let paused = snapshot_with(TorrentState::Paused, 1024, 1024, 0.0);
        let decision = evaluate(true, &[downloading, paused]);
        assert!(!decision.ready);
        assert_eq!(decision.blockers.len(), 2);
        assert_eq!(decision.blockers[0].id, 7);
        assert_eq!(decision.blockers[0].name, "Фильм");
        assert_eq!(decision.blockers[0].reason, "загрузка 50%");
        assert_eq!(decision.blockers[1].reason, "загрузка на паузе");
    }

    #[test]
    fn shutdown_args_match_contract() {
        assert_eq!(
            shutdown_args(60),
            vec![
                "/s".to_string(),
                "/f".to_string(),
                "/t".to_string(),
                "60".to_string(),
                "/c".to_string(),
                "Torrenta: все загрузки завершены".to_string(),
            ]
        );
        assert_eq!(abort_args(), vec!["/a".to_string()]);
    }

    #[test]
    fn countdown_starts_at_delay_and_reaches_zero() {
        let state = AutoShutdown::new();
        assert_eq!(state.pending_seconds(), None);
        assert!(!state.is_scheduled());

        assert_eq!(state.begin(), SHUTDOWN_DELAY_SECS);
        assert_eq!(state.pending_seconds(), Some(SHUTDOWN_DELAY_SECS));
        assert!(state.is_scheduled());

        for expected in (0..SHUTDOWN_DELAY_SECS).rev() {
            assert_eq!(state.tick(), Some(expected));
            assert_eq!(state.pending_seconds(), Some(expected));
        }
        assert_eq!(state.tick(), None);
        assert_eq!(state.pending_seconds(), Some(0));
    }

    #[test]
    fn reset_clears_countdown() {
        let state = AutoShutdown::new();
        assert!(!state.reset());

        state.begin();
        assert!(state.tick().is_some());
        assert!(state.reset());
        assert_eq!(state.pending_seconds(), None);
        assert!(!state.is_scheduled());
        assert_eq!(state.tick(), None);
    }

    #[test]
    fn tick_without_begin_is_noop() {
        let state = AutoShutdown::new();
        assert_eq!(state.tick(), None);
        assert_eq!(state.pending_seconds(), None);
    }

    #[test]
    fn startup_with_finished_torrents_needs_new_work_or_explicit_enable() {
        let state = AutoShutdown::new();
        assert!(!state.take_permission(), "до восстановления разрешения нет");
        state.mark_restore_complete();
        assert!(
            !state.take_permission(),
            "после старта со всеми завершёнными таймер сам не взводится"
        );

        // Новая незавершённая загрузка после восстановления даёт разрешение,
        // когда она завершится.
        state.note_unfinished();
        assert!(state.take_permission());
        assert!(!state.take_permission(), "разрешение одноразовое");

        // Явное включение пользователем разрешает выключение и без новых загрузок.
        state.request_arm();
        assert!(state.take_permission());
        assert!(!state.take_permission());
    }

    #[test]
    fn begin_consumes_permission_and_reset_keeps_it_for_retry() {
        let state = AutoShutdown::new();
        state.mark_restore_complete();
        state.note_unfinished();
        state.begin();
        assert!(!state.take_permission());

        // Если торрент снова стал незавершённым и таймер снят, после его
        // завершения разрешение должно появиться снова.
        state.note_unfinished();
        assert!(state.reset());
        assert!(state.take_permission());
    }

    #[test]
    fn errors_are_stored_and_cleared() {
        let state = AutoShutdown::new();
        state.set_error("сбой");
        assert_eq!(state.error().as_deref(), Some("сбой"));
        state.clear_error();
        assert_eq!(state.error(), None);
        state.set_error("сбой");
        state.begin();
        assert_eq!(state.error(), None);
    }

    #[test]
    fn shared_state_is_send_and_sync() {
        fn assert_sync<T: Send + Sync>() {}
        assert_sync::<AutoShutdown>();
        assert_sync::<AutoShutdownDto>();

        let dto = AutoShutdownDto {
            enabled: true,
            pending_seconds: Some(SHUTDOWN_DELAY_SECS),
            blockers: Vec::new(),
            error: None,
        };
        let json = serde_json::to_string(&dto).expect("DTO должен сериализоваться");
        assert_eq!(
            json,
            r#"{"enabled":true,"pending_seconds":60,"blockers":[],"error":null}"#
        );

        let event = AutoShutdownEvent::cancelled();
        let json = serde_json::to_string(&event).expect("событие должно сериализоваться");
        assert_eq!(
            json,
            r#"{"enabled":false,"pending_seconds":null,"blockers":[],"error":null}"#
        );
    }
}
