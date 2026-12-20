//! Разделяемое состояние Tauri-приложения: движок, настройки, DTO для фронтенда.
//!
//! Здесь нет ни одной команды и ни одного `unwrap` на рабочих путях: модуль
//! отдаёт данные, которые команды сериализуют в ответ, а тикер — в событие
//! `engine://state`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::Serialize;
use torrent_core::{
    EngineError, FilePriority, GlobalTotals, TorrentManager, TorrentSnapshot, TorrentState,
};

use crate::auto_shutdown::{self, AutoShutdown, AutoShutdownDto};
use crate::autostart;
use crate::settings::{self, SettingsDto};

/// Событие с полным снимком состояния (payload — [`AppStateDto`]).
pub const STATE_EVENT: &str = "engine://state";
/// Дополнительное событие с отдельными сигналами движка (payload — `EngineEvent`).
pub const ENGINE_EVENT: &str = "engine://event";
/// Период тикера состояния.
pub const TICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
/// «Значимые» изменения отправляются не чаще одного раза в секунду.
pub const SIGNIFICANT_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Имя приложения (используется в интерфейсе и строке состояния).
pub const APP_NAME: &str = "Torrenta";

/// Статическая информация о приложении для строки состояния фронтенда.
#[derive(Debug, Clone, Serialize)]
pub struct AppInfoDto {
    /// Отображаемое имя приложения.
    pub name: String,
    /// Версия приложения.
    pub version: String,
    /// Версия движка `torrent-core`.
    pub engine: String,
    /// Фактический порт входящих подключений (`0` — ещё не выбран).
    pub listen_port: u16,
    /// Платформа в виде `os-arch`.
    pub platform: String,
}

impl AppInfoDto {
    /// Собирает информацию о приложении; `listen_port` берётся у движка.
    pub fn new(listen_port: u16) -> Self {
        Self {
            name: APP_NAME.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            engine: format!("torrent-core {}", env!("CARGO_PKG_VERSION")),
            listen_port,
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        }
    }
}

/// Полный снимок состояния, который получает фронтенд (событие и `get_state`).
#[derive(Debug, Clone, Serialize)]
pub struct AppStateDto {
    /// Все торренты движка.
    pub torrents: Vec<TorrentSnapshot>,
    /// Суммарные показатели по всем торрентам.
    pub totals: GlobalTotals,
    /// Текущие настройки.
    pub settings: SettingsDto,
    /// Информация о приложении.
    pub app: AppInfoDto,
}

impl AppStateDto {
    /// Хеши состояния: «значимая» часть и «живая» (скорости, объёмы, ETA).
    ///
    /// Значимая часть — состояние, ошибки, прогресс с точностью 0.1 %, число
    /// пиров и кусков, настройки: именно она решает, отправлять ли событие при
    /// отсутствии видимых изменений. Живая часть меняется почти каждый тик, и
    /// именно она отправляется всегда.
    pub fn fingerprints(&self) -> StateFingerprint {
        let mut significant = DefaultHasher::new();
        let mut dynamic = DefaultHasher::new();

        let totals = &self.totals;
        totals.torrents.hash(&mut significant);
        totals.active.hash(&mut significant);
        totals.downloaded_bytes.hash(&mut dynamic);
        totals.uploaded_bytes.hash(&mut dynamic);
        totals.down_rate.to_bits().hash(&mut dynamic);
        totals.up_rate.to_bits().hash(&mut dynamic);

        self.settings.hash(&mut significant);

        for torrent in &self.torrents {
            torrent.id.hash(&mut significant);
            torrent.name.hash(&mut significant);
            state_code(torrent.state).hash(&mut significant);
            match &torrent.error {
                Some(error) => {
                    1u8.hash(&mut significant);
                    error.hash(&mut significant);
                }
                None => 0u8.hash(&mut significant),
            }
            torrent.pieces_have.hash(&mut significant);
            torrent.piece_count.hash(&mut significant);
            torrent.peers_connected.hash(&mut significant);
            torrent.peers_known.hash(&mut significant);
            progress_permille(torrent.progress).hash(&mut significant);
            torrent.total_bytes.hash(&mut significant);
            torrent.wanted_bytes.hash(&mut significant);
            torrent.down_limit_kib.hash(&mut significant);
            torrent.up_limit_kib.hash(&mut significant);
            // Переход «лимит раздачи достигнут» виден в интерфейсе (значок на
            // карточке) и происходит один раз, поэтому это значимое изменение.
            torrent.seed_limit_reached.hash(&mut significant);
            // Переключатели, доступные из карточки: последовательная загрузка,
            // редактор трекеров, путь и раскладка. Без них на стоящем торренте
            // (нулевые скорости) изменение не попадало в значимый отпечаток.
            torrent.sequential.hash(&mut significant);
            torrent.save_path.hash(&mut significant);
            torrent.content_layout.hash(&mut significant);
            for tracker in &torrent.trackers {
                tracker.hash(&mut significant);
            }

            for file in &torrent.files {
                file.path.hash(&mut significant);
                file.length.hash(&mut significant);
                u8::from(file.selected).hash(&mut significant);
                // Приоритет виден в интерфейсе и меняется командами 1.3, поэтому
                // его изменение тоже должно отправлять событие состояния.
                priority_code(file.priority).hash(&mut significant);
                file.downloaded.hash(&mut significant);
            }

            torrent.downloaded_bytes.hash(&mut dynamic);
            torrent.uploaded_bytes.hash(&mut dynamic);
            torrent.down_rate.to_bits().hash(&mut dynamic);
            torrent.up_rate.to_bits().hash(&mut dynamic);
            torrent.eta_seconds.hash(&mut dynamic);
            // Ratio растёт почти каждый тик, как и скорости: без него счётчик в
            // интерфейсе «замирал» бы до следующего значимого изменения.
            torrent
                .seed_ratio
                .unwrap_or(f64::INFINITY)
                .to_bits()
                .hash(&mut dynamic);
        }

        StateFingerprint {
            significant: significant.finish(),
            dynamic: dynamic.finish(),
        }
    }
}

/// Два хеша состояния: «значимый» и «живой».
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateFingerprint {
    /// Состояние, ошибки, прогресс (0.1 %), пиры, куски, настройки.
    pub significant: u64,
    /// Скорости, объёмы, ETA.
    pub dynamic: u64,
}

/// Общее состояние приложения, которым владеет Tauri (`app.manage`).
///
/// Держит движок, актуальные настройки и пути конфигурации. Все методы
/// безопасны к «отравленным» блокировкам — паник на рабочих путях нет.
pub struct AppEngine {
    /// Движок торрентов (создаётся один раз при старте).
    pub manager: Arc<TorrentManager>,
    /// Текущие настройки (источник истины для `get_settings`).
    settings: RwLock<SettingsDto>,
    /// Каталог данных приложения: `%APPDATA%` или `TorrentaData` рядом с exe
    /// (выбирается один раз при старте, см. [`settings::resolve_data_dir`]).
    app_dir: PathBuf,
    /// Путь к `settings.json`.
    settings_path: PathBuf,
    /// Каталог загрузки по умолчанию (системный «Загрузки»).
    fallback_dir: PathBuf,
    /// `true`, если данные лежат рядом с исполняемым файлом (портативный режим).
    portable: bool,
    /// Обратный отсчёт автовыключения (делится с наблюдателем).
    auto_shutdown: Arc<AutoShutdown>,
}

impl AppEngine {
    /// Создаёт состояние приложения.
    ///
    /// `app_dir` — уже разрешённый каталог данных (см.
    /// [`settings::resolve_data_dir`]), `portable` — признак портативного режима.
    pub fn new(
        manager: Arc<TorrentManager>,
        settings: SettingsDto,
        app_dir: PathBuf,
        fallback_dir: PathBuf,
        portable: bool,
    ) -> Self {
        let settings_path = settings::settings_path(&app_dir);
        Self {
            manager,
            settings: RwLock::new(settings),
            app_dir,
            settings_path,
            fallback_dir,
            portable,
            auto_shutdown: Arc::new(AutoShutdown::new()),
        }
    }

    /// Каталог данных приложения.
    pub fn app_dir(&self) -> &Path {
        &self.app_dir
    }

    /// `true`, если приложение работает в портативном режиме.
    pub fn portable(&self) -> bool {
        self.portable
    }

    /// Путь к текущему исполняемому файлу (цель привязки `.torrent`-файлов).
    ///
    /// Читается при каждом вызове, а не кэшируется: в портативном режиме exe
    /// лежит рядом с данными, и привязка должна вести именно на работающую
    /// копию, а не на путь, запомненный при старте.
    pub fn exe_path(&self) -> Option<PathBuf> {
        std::env::current_exe().ok()
    }

    /// Путь к файлу настроек.
    pub fn settings_path(&self) -> &Path {
        &self.settings_path
    }

    /// Каталог загрузки по умолчанию.
    pub fn fallback_dir(&self) -> &Path {
        &self.fallback_dir
    }

    /// Копия текущих настроек.
    pub fn settings(&self) -> SettingsDto {
        match self.settings.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Статическая информация о приложении.
    pub fn app_info(&self) -> AppInfoDto {
        AppInfoDto::new(self.manager.listen_port())
    }

    /// Полный снимок состояния для `get_state` и события `engine://state`.
    pub fn state(&self) -> AppStateDto {
        AppStateDto {
            torrents: self.manager.snapshot(),
            totals: self.manager.totals(),
            settings: self.settings(),
            app: self.app_info(),
        }
    }

    /// Проверяет, сохраняет на диск, применяет к движку и запоминает настройки.
    ///
    /// Порядок важен: сначала валидация, затем автозапуск, затем запись, и только
    /// потом применение к движку — при ошибке на любом шаге настройки не меняются
    /// ни в памяти, ни в файле, ни в реестре.
    pub fn apply_settings(&self, next: SettingsDto) -> Result<SettingsDto, String> {
        let prepared = settings::prepare(next, &self.fallback_dir)?;

        // Автозапуск живёт в реестре, а не в `settings.json`, поэтому обновляем его
        // до сохранения: если реестр недоступен, пользователь увидит ошибку, а
        // настройки останутся прежними.
        let current = self.settings();
        let autostart_changed = prepared.autostart != current.autostart;
        if autostart_changed {
            autostart::apply(prepared.autostart)?;
        }

        if let Err(err) = settings::save(&self.settings_path, &prepared) {
            // Запись на диск не удалась — возвращаем реестр к прежнему состоянию,
            // иначе автозапуск разойдётся с настройками.
            if autostart_changed {
                if let Err(revert) = autostart::apply(current.autostart) {
                    eprintln!(
                        "[torrenta] не удалось вернуть автозапуск к значению {}: {revert}",
                        current.autostart
                    );
                }
            }
            return Err(err);
        }

        self.manager
            .set_config(settings::to_engine_config(&prepared));
        match self.settings.write() {
            Ok(mut guard) => *guard = prepared.clone(),
            Err(poisoned) => *poisoned.into_inner() = prepared.clone(),
        }
        Ok(prepared)
    }

    /// Запоминает каталог загрузки в истории диалога добавления (1.10).
    ///
    /// Как в qBittorrent (`AddNewTorrentDialog::updatePathHistory`): запись
    /// добавляется при успешном добавлении торрента, повтор перемещает каталог
    /// в начало. Сохраняем сразу — история должна переживать перезапуск, даже
    /// если больше ничего в настройках не менялось. Ошибка записи не должна
    /// ломать добавление, поэтому возвращается как `Err` для журнала.
    pub fn remember_save_path(
        &self,
        path: &str,
        remember_last: Option<bool>,
    ) -> Result<SettingsDto, String> {
        let mut next = self.settings();
        let mut changed = next.remember_save_path(path);
        if let Some(flag) = remember_last {
            if next.remember_last_save_path != flag {
                next.remember_last_save_path = flag;
                changed = true;
            }
        }
        if !changed {
            return Ok(next);
        }
        let prepared = settings::prepare(next, &self.fallback_dir)?;
        settings::save(&self.settings_path, &prepared)?;
        match self.settings.write() {
            Ok(mut guard) => *guard = prepared.clone(),
            Err(poisoned) => *poisoned.into_inner() = prepared.clone(),
        }
        Ok(prepared)
    }

    /// Текущее состояние автовыключения для фронтенда.
    pub fn auto_shutdown_dto(&self) -> AutoShutdownDto {
        let enabled = self.settings().auto_shutdown;
        let decision = auto_shutdown::evaluate(enabled, &self.manager.snapshot());
        AutoShutdownDto {
            enabled,
            pending_seconds: self.auto_shutdown.pending_seconds(),
            blockers: if enabled {
                decision.blockers
            } else {
                Vec::new()
            },
            error: self.auto_shutdown.error(),
        }
    }

    /// Включает или выключает автовыключение и сохраняет настройку на диск.
    ///
    /// При выключении попутно снимает уже взведённый системный таймер: иначе
    /// Windows выключил бы компьютер, хотя пользователь передумал.
    pub fn set_auto_shutdown(&self, enabled: bool) -> Result<AutoShutdownDto, String> {
        let mut next = self.settings();
        if next.auto_shutdown != enabled {
            next.auto_shutdown = enabled;
            let applied = self.apply_settings(next)?;
            if applied.auto_shutdown {
                // Явное включение пользователем разрешает взвод даже если все
                // загрузки уже завершены; при старте из settings.json такого
                // разрешения нет.
                self.auto_shutdown.request_arm();
            } else {
                self.cancel_auto_shutdown();
            }
        } else if enabled {
            // Повторное включение уже включённой настройки — явное действие.
            self.auto_shutdown.request_arm();
        }
        Ok(self.auto_shutdown_dto())
    }

    /// Снимает отсчёт и системный таймер выключения.
    ///
    /// Возвращает `true`, если отменять было что: по этому признаку команда
    /// решает, отправлять ли событие `engine://auto-shutdown`.
    pub fn cancel_auto_shutdown(&self) -> bool {
        self.auto_shutdown.clear_permission();
        let was_active = self.auto_shutdown.reset();
        if was_active {
            if let Err(err) = auto_shutdown::cancel_system_shutdown() {
                eprintln!("[torrenta] не удалось отменить выключение компьютера: {err}");
                self.auto_shutdown.set_error(err);
            }
        }
        was_active
    }

    /// Взводит системный таймер и начинает обратный отсчёт.
    ///
    /// При ошибке запуска `shutdown.exe` отсчёт не начинается, чтобы интерфейс
    /// не показывал таймер, за которым ничего не стоит; ошибка сохраняется для
    /// показа и повторной попытки.
    pub fn arm_auto_shutdown(&self) -> Result<u32, String> {
        if let Err(err) = auto_shutdown::schedule_system_shutdown() {
            self.auto_shutdown.set_error(err.clone());
            return Err(err);
        }
        Ok(self.auto_shutdown.begin())
    }

    /// Сообщает автовыключению, что сессия уже восстановлена.
    ///
    /// До этого момента наблюдатель не взводит таймер: иначе при включённой
    /// настройке и частично восстановленном списке он мог бы сработать раньше
    /// времени или, наоборот, отменить уже ненужный таймер.
    pub fn mark_restore_complete(&self) {
        self.auto_shutdown.mark_restore_complete();
    }

    /// Завершено ли восстановление сессии (нужно и сохранению сессии).
    pub fn restore_complete(&self) -> bool {
        self.auto_shutdown.restore_complete()
    }

    /// Владеющая ссылка на состояние отсчёта — для фоновой задачи.
    pub fn auto_shutdown_handle(&self) -> Arc<AutoShutdown> {
        Arc::clone(&self.auto_shutdown)
    }
}

/// Числовой код состояния торрента для хеширования (у `TorrentState` нет `Hash`).
fn state_code(state: TorrentState) -> u8 {
    match state {
        TorrentState::Queued => 0,
        TorrentState::Metadata => 1,
        TorrentState::Checking => 7,
        TorrentState::Downloading => 2,
        TorrentState::Seeding => 3,
        TorrentState::Paused => 4,
        TorrentState::Completed => 5,
        TorrentState::Error => 6,
        // Страховка на случай расширения перечисления в движке.
        #[allow(unreachable_patterns)]
        _ => 8,
    }
}

/// Числовой код приоритета файла для «значимого» хеша состояния.
fn priority_code(priority: FilePriority) -> u8 {
    match priority {
        FilePriority::Skip => 0,
        FilePriority::Low => 1,
        FilePriority::Normal => 2,
        FilePriority::High => 3,
    }
}

/// Прогресс в промилле (0.1 %) — «значимая» точность для события состояния.
fn progress_permille(progress: f64) -> i64 {
    let clamped = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (clamped * 1000.0).round() as i64
}

/// Человеческий текст ошибки движка (сообщения уже на русском в `Display`).
pub fn engine_error_text(error: &EngineError) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn torrent(id: u64, state: TorrentState) -> TorrentSnapshot {
        TorrentSnapshot {
            id,
            content_layout: torrent_core::ContentLayout::Original,
            name: format!("torrent-{id}"),
            info_hash: "0123456789abcdef0123456789abcdef01234567".to_string(),
            state,
            error: None,
            total_bytes: 1024,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            progress: 0.0,
            piece_count: 16,
            piece_length: 64,
            pieces_have: 0,
            peers_connected: 0,
            peers_known: 0,
            down_rate: 0.0,
            up_rate: 0.0,
            eta_seconds: None,
            // P2: счётчик ratio и признак «лимит раздачи достигнут» приходят из
            // движка, у нового торрента они нулевые.
            seed_ratio: Some(0.0),
            seed_limit_reached: false,
            wanted_bytes: 1024,
            remaining_bytes: 1024,
            swarm_seeds: 0,
            swarm_leechers: 0,
            down_limit_kib: 0,
            up_limit_kib: 0,
            save_path: "C:\\Torrents".to_string(),
            added_at: 1_700_000_000,
            files: Vec::new(),
            trackers: Vec::new(),
            tracker_status: Vec::new(),
            peers: Vec::new(),
            // P3: у нового торрента порядок скачивания обычный.
            sequential: false,
        }
    }

    fn state_with(torrents: Vec<TorrentSnapshot>) -> AppStateDto {
        AppStateDto {
            torrents,
            totals: GlobalTotals {
                torrents: 1,
                active: 1,
                down_rate: 0.0,
                up_rate: 0.0,
                downloaded_bytes: 0,
                uploaded_bytes: 0,
            },
            settings: SettingsDto::default(),
            app: AppInfoDto::new(6881),
        }
    }

    #[test]
    fn fingerprints_are_stable_for_identical_state() {
        let state = state_with(vec![torrent(1, TorrentState::Downloading)]);
        assert_eq!(state.fingerprints(), state.fingerprints());
        let other = state_with(vec![torrent(1, TorrentState::Downloading)]);
        assert_eq!(state.fingerprints(), other.fingerprints());
    }

    #[test]
    fn state_change_is_significant() {
        let a = state_with(vec![torrent(1, TorrentState::Downloading)]);
        let b = state_with(vec![torrent(1, TorrentState::Paused)]);
        assert_ne!(a.fingerprints().significant, b.fingerprints().significant);
    }

    #[test]
    fn progress_changes_in_significant_part() {
        let mut a = state_with(vec![torrent(1, TorrentState::Downloading)]);
        let mut b = a.clone();
        a.torrents[0].progress = 0.5;
        b.torrents[0].progress = 0.5;
        assert_eq!(a.fingerprints(), b.fingerprints());

        // Разница меньше 0.1 % считается шумом.
        b.torrents[0].progress = 0.500_04;
        assert_eq!(a.fingerprints().significant, b.fingerprints().significant);

        b.torrents[0].progress = 0.61;
        assert_ne!(a.fingerprints().significant, b.fingerprints().significant);
    }

    #[test]
    fn peer_and_error_changes_are_significant() {
        let a = state_with(vec![torrent(1, TorrentState::Downloading)]);
        let mut b = state_with(vec![torrent(1, TorrentState::Downloading)]);

        b.torrents[0].peers_connected = 3;
        assert_ne!(a.fingerprints().significant, b.fingerprints().significant);

        let mut c = state_with(vec![torrent(1, TorrentState::Downloading)]);
        c.torrents[0].error = Some("ошибка трекера".to_string());
        assert_ne!(a.fingerprints().significant, c.fingerprints().significant);
    }

    #[test]
    fn rates_land_in_dynamic_part() {
        let a = state_with(vec![torrent(1, TorrentState::Downloading)]);
        let mut b = state_with(vec![torrent(1, TorrentState::Downloading)]);
        b.torrents[0].down_rate = 1024.5;
        b.totals.down_rate = 1024.5;

        assert_eq!(a.fingerprints().significant, b.fingerprints().significant);
        assert_ne!(a.fingerprints().dynamic, b.fingerprints().dynamic);
    }

    #[test]
    fn seed_ratio_lands_in_dynamic_and_limit_flag_is_significant() {
        // Ratio растёт на каждом тике — он должен попадать в живую часть, иначе
        // счётчик в интерфейсе не обновлялся бы.
        let a = state_with(vec![torrent(1, TorrentState::Seeding)]);
        let mut b = a.clone();
        b.torrents[0].seed_ratio = Some(1.25);
        assert_eq!(a.fingerprints().significant, b.fingerprints().significant);
        assert_ne!(a.fingerprints().dynamic, b.fingerprints().dynamic);

        // Достижение лимита раздачи — разовое событие, его место в значимой
        // части: интерфейс должен показать значок, даже если скорости нулевые.
        let mut limited = a.clone();
        limited.torrents[0].seed_limit_reached = true;
        assert_ne!(
            a.fingerprints().significant,
            limited.fingerprints().significant
        );
    }

    #[test]
    fn settings_change_is_significant() {
        let a = state_with(vec![torrent(1, TorrentState::Downloading)]);
        let mut b = state_with(vec![torrent(1, TorrentState::Downloading)]);
        b.settings.max_peers = 120;
        assert_ne!(a.fingerprints().significant, b.fingerprints().significant);
    }

    #[test]
    fn file_selection_and_limits_are_significant() {
        use torrent_core::FileView;

        let mut a = state_with(vec![torrent(1, TorrentState::Downloading)]);
        a.torrents[0].files = vec![FileView {
            path: "a.bin".to_string(),
            length: 10,
            downloaded: 0,
            selected: true,
            priority: FilePriority::Normal,
        }];
        let b = a.clone();
        assert_eq!(a.fingerprints(), b.fingerprints());

        let mut changed = a.clone();
        changed.torrents[0].files[0].selected = false;
        assert_ne!(
            a.fingerprints().significant,
            changed.fingerprints().significant,
            "смена выбора файлов должна попадать в значимую часть"
        );

        let mut limited = a.clone();
        limited.torrents[0].down_limit_kib = 256;
        assert_ne!(
            a.fingerprints().significant,
            limited.fingerprints().significant
        );

        let mut limited = a.clone();
        limited.torrents[0].up_limit_kib = 64;
        assert_ne!(
            a.fingerprints().significant,
            limited.fingerprints().significant
        );

        let mut wanted = a.clone();
        wanted.torrents[0].wanted_bytes = 5;
        assert_ne!(
            a.fingerprints().significant,
            wanted.fingerprints().significant
        );

        let mut prioritized = a.clone();
        prioritized.torrents[0].files[0].priority = FilePriority::High;
        assert_ne!(
            a.fingerprints().significant,
            prioritized.fingerprints().significant,
            "смена приоритета файла должна попадать в значимую часть"
        );
    }

    #[test]
    fn engine_errors_are_human_readable_russian() {
        assert_eq!(
            engine_error_text(&EngineError::NotFound(7)),
            "торрент 7 не найден"
        );
        assert!(
            engine_error_text(&EngineError::Duplicate("ubuntu.iso".into()))
                .contains("уже добавлен")
        );
        assert!(
            engine_error_text(&EngineError::Metainfo("нет announce".into()))
                .contains("некорректный .torrent")
        );
        assert!(engine_error_text(&EngineError::Magnet("bad xt".into()))
            .contains("некорректная magnet-ссылка"));
        assert!(engine_error_text(&EngineError::Io("нет доступа".into()))
            .contains("ошибка ввода-вывода"));
    }

    #[test]
    fn app_info_has_expected_shape() {
        let info = AppInfoDto::new(51413);
        assert_eq!(info.name, APP_NAME);
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert!(info.engine.starts_with("torrent-core "));
        assert_eq!(info.listen_port, 51413);
        assert!(info.platform.contains('-'));
    }

    #[test]
    fn progress_permille_clamps_and_survives_nan() {
        assert_eq!(progress_permille(0.0), 0);
        assert_eq!(progress_permille(1.0), 1000);
        assert_eq!(progress_permille(1.5), 1000);
        assert_eq!(progress_permille(-1.0), 0);
        assert_eq!(progress_permille(f64::NAN), 0);
        assert_eq!(progress_permille(0.5004), 500);
    }
}
