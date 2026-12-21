//! Глобальные лимиты соединений и темпа подключений (1.9.5).
//!
//! Проверяют, что несколько торрентов делят один лимит пиров и один темп
//! новых подключений, а очередь кандидатов ограничена.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Corruption, MockSeeder, MockTracker, Sample, TrackerReply, PIECE_LENGTH};
use torrent_core::{EngineConfig, TorrentManager};

fn test_config(download_dir: &std::path::Path) -> EngineConfig {
    EngineConfig {
        download_dir: download_dir.to_path_buf(),
        listen_port: 0,
        dht: false,
        port_mapping: false,
        ..EngineConfig::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn global_connection_limit_spans_all_torrents() {
    let temp = tempfile::tempdir().expect("временный каталог");
    let config = EngineConfig {
        global_max_connections: 2,
        connection_speed: 100,
        max_peers_per_torrent: 50,
        max_active_downloads: 5,
        max_active_seeds: 5,
        ..test_config(&temp.path().join("downloads"))
    };
    let manager = TorrentManager::new(config);
    let mut trackers = Vec::new();
    let mut seeders = Vec::new();
    for index in 0..3 {
        let name = format!("limit-{index}");
        let file = format!("file-{index}.bin");
        let sample = Arc::new(Sample::new(&name, PIECE_LENGTH, &[(&file, 20_000)]));
        let seeder = MockSeeder::start(sample.clone(), Corruption::None).await;
        let tracker =
            MockTracker::start_with_interval(TrackerReply::Peers(vec![seeder.addr]), 600).await;
        let torrent = sample.torrent_bytes(&tracker.url());
        trackers.push(tracker);
        seeders.push(seeder);
        manager
            .add_file(torrent, None)
            .await
            .expect("торрент должен добавиться");
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snapshots = manager.snapshot();
        let total: u32 = snapshots.iter().map(|item| item.peers_connected).sum();
        let diag = manager.diagnostics();
        assert!(
            total <= 2,
            "глобальный лимит 2 превышен: подключено {total} пиров"
        );
        assert!(
            diag.connections <= 2,
            "счётчик соединений превысил лимит: {}",
            diag.connections
        );
        assert!(
            diag.connections + diag.connecting <= 2,
            "активные соединения ({}) + попытки ({}) превысили глобальный лимит 2",
            diag.connections,
            diag.connecting
        );
        if total == 2 && diag.connecting == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "не дождались заполнения глобального лимита: peers={total}, diag={diag:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Третий торрент остаётся в очереди кандидатов и не создаёт соединений.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let total: u32 = manager
        .snapshot()
        .iter()
        .map(|item| item.peers_connected)
        .sum();
    assert_eq!(
        total, 2,
        "после заполнения лимита новых пиров быть не должно"
    );
    let diag = manager.diagnostics();
    assert!(
        diag.pending_candidates > 0,
        "лишний кандидат должен ждать в очереди, а не подключаться"
    );
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn global_connection_speed_limits_every_torrent_together() {
    let temp = tempfile::tempdir().expect("временный каталог");
    let config = EngineConfig {
        global_max_connections: 50,
        connection_speed: 10,
        max_peers_per_torrent: 500,
        utp: false,
        ..test_config(&temp.path().join("downloads"))
    };
    let manager = TorrentManager::new(config);
    let mut trackers = Vec::new();
    for index in 0..3 {
        let name = format!("pace-{index}");
        let file = format!("pace-{index}.bin");
        let sample = Arc::new(Sample::new(&name, PIECE_LENGTH, &[(&file, 20_000)]));
        // 167 закрытых локальных портов на торрент: 501 кандидат всего.
        let peers: Vec<std::net::SocketAddr> = (0..167)
            .map(|slot| std::net::SocketAddr::from(([127, 0, 0, 1], 40_000 + index * 167 + slot)))
            .collect();
        let tracker = MockTracker::start_with_interval(TrackerReply::Peers(peers), 600).await;
        let torrent = sample.torrent_bytes(&tracker.url());
        trackers.push(tracker);
        manager
            .add_file(torrent, None)
            .await
            .expect("торрент должен добавиться");
    }

    tokio::time::sleep(Duration::from_secs(4)).await;
    let diag = manager.diagnostics();
    println!(
        "connection-speed 4s: attempts_total={} attempts_per_sec={} connections={} connecting={} pending={}",
        diag.dial_attempts_total,
        diag.dial_attempts_per_sec,
        diag.connections,
        diag.connecting,
        diag.pending_candidates
    );
    // Стартовое ведро пустое: за 4 секунды при темпе 10/с — около 40 попыток,
    // с запасом на границы тиков не больше 55 за 5 секунд.
    assert!(
        diag.dial_attempts_total <= 55,
        "темп превышен: {} попыток за ~4 с (лимит 10/с)",
        diag.dial_attempts_total
    );
    assert!(
        diag.dial_attempts_total >= 10,
        "подключения не начинались вовсе: {}",
        diag.dial_attempts_total
    );
    assert!(
        diag.dial_attempts_per_sec <= 12,
        "за последнюю секунду начато {} попыток при лимите 10/с",
        diag.dial_attempts_per_sec
    );
    assert!(
        diag.connections + diag.connecting <= 50,
        "соединения и попытки превысили глобальный лимит: {} + {}",
        diag.connections,
        diag.connecting
    );
    assert!(
        diag.pending_candidates <= 3 * 256,
        "очередь кандидатов не ограничена: {}",
        diag.pending_candidates
    );
    assert!(
        diag.pending_candidates > 0,
        "кандидаты должны ждать очереди"
    );
    manager.shutdown().await;
}
