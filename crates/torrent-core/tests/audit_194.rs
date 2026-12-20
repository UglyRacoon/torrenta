//! Регрессии 1.9.4: независимый учёт трекеров и ложные ошибки.
//!
//! Сеть только локальная: mock-трекеры на 127.0.0.1.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{require_snapshot, wait_for, MockTracker, Sample, TrackerReply, PIECE_LENGTH};
use torrent_core::{EngineConfig, TorrentManager, TorrentState, TrackerHealthState};

fn test_config(download_dir: &std::path::Path) -> EngineConfig {
    EngineConfig {
        download_dir: download_dir.to_path_buf(),
        listen_port: 0,
        dht: false,
        ..EngineConfig::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_failed_tracker_does_not_mark_torrent_error_while_another_works() {
    let temp = tempfile::tempdir().expect("временный каталог");
    let sample = Arc::new(Sample::new(
        "audit-trackers-mixed",
        PIECE_LENGTH,
        &[("mixed.bin", 20_000)],
    ));
    // Большой интервал: успешный трекер больше не объявится, поэтому старый
    // код оставил бы торрент в Error до 10 минут.
    let healthy = MockTracker::start_with_interval(TrackerReply::Peers(Vec::new()), 600).await;
    let broken = MockTracker::start_with_interval(
        TrackerReply::Failure("нет IPv6-маршрута".to_string()),
        600,
    )
    .await;
    let manager = TorrentManager::new(test_config(&temp.path().join("downloads")));
    let bytes = sample.torrent_bytes_with_trackers(&[&broken.url(), &healthy.url()]);
    let id = manager
        .add_file(bytes, None)
        .await
        .expect("торрент с двумя трекерами должен добавиться");

    let snap = wait_for(
        &manager,
        id,
        Duration::from_secs(15),
        "оба трекера опрошены",
        |item| {
            item.tracker_status.len() == 2
                && item
                    .tracker_status
                    .iter()
                    .any(|status| status.state == TrackerHealthState::Error)
                && item
                    .tracker_status
                    .iter()
                    .any(|status| status.state == TrackerHealthState::Ok)
        },
    )
    .await;
    assert_ne!(
        snap.state,
        TorrentState::Error,
        "сбой одного трекера при живом втором не должен ронять весь торрент"
    );
    assert!(
        snap.error.is_none(),
        "ошибки торрента быть не должно: {:?}",
        snap.error
    );
    let failed = snap
        .tracker_status
        .iter()
        .find(|status| status.state == TrackerHealthState::Error)
        .expect("статус сбойного трекера");
    assert!(
        failed
            .message
            .as_deref()
            .unwrap_or("")
            .contains("нет IPv6-маршрута"),
        "в статусе трекера должна быть причина: {:?}",
        failed.message
    );

    // Даём второму циклу шанс записать ошибку, если бы агрегация была старой.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let later = require_snapshot(&manager, id);
    assert_ne!(later.state, TorrentState::Error);
    assert!(later.error.is_none());
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completion_is_announced_immediately_and_again_after_new_files() {
    use common::{Corruption, MockSeeder};
    use torrent_core::AddOptions;

    let temp = tempfile::tempdir().expect("временный каталог");
    let sample = Arc::new(Sample::new(
        "audit-completed-event",
        PIECE_LENGTH,
        &[("first.bin", 20_000), ("second.bin", 20_000)],
    ));
    let seeder = MockSeeder::start(sample.clone(), Corruption::None).await;
    // Большой интервал: событие completed обязано уйти по побудке, а не по
    // расписанию через 10 минут.
    let tracker =
        MockTracker::start_with_interval(TrackerReply::Peers(vec![seeder.addr]), 600).await;
    let manager = TorrentManager::new(test_config(&temp.path().join("downloads")));
    let id = manager
        .add_file_with(
            sample.torrent_bytes(&tracker.url()),
            AddOptions {
                save_path: None,
                files: Some(vec![0]),
                content_layout: None,
            },
        )
        .await
        .expect("торрент с выбором одного файла");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !tracker
        .log()
        .iter()
        .any(|announce| announce.event.as_deref() == Some("completed"))
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "event=completed не отправлен сразу после завершения: {:?}",
            tracker.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let snap = require_snapshot(&manager, id);
    assert!(
        matches!(snap.state, TorrentState::Seeding | TorrentState::Completed),
        "торрент должен быть завершён: {:?}",
        snap.state
    );

    // Расширяем выбор файлов: торрент снова недокачан, а после повторного
    // завершения трекер должен получить новый event=completed.
    manager
        .set_file_selection(id, vec![0, 1])
        .expect("выбор файлов применяется");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    while tracker
        .log()
        .iter()
        .filter(|announce| announce.event.as_deref() == Some("completed"))
        .count()
        < 2
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "повторный event=completed не отправлен: {:?}",
            tracker.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_trackers_failed_marks_error_with_summary() {
    let temp = tempfile::tempdir().expect("временный каталог");
    let sample = Arc::new(Sample::new(
        "audit-trackers-all-failed",
        PIECE_LENGTH,
        &[("down.bin", 20_000)],
    ));
    let first = MockTracker::start_with_interval(
        TrackerReply::Failure("сервер недоступен".to_string()),
        600,
    )
    .await;
    let second =
        MockTracker::start_with_interval(TrackerReply::Failure("таймаут".to_string()), 600).await;
    let manager = TorrentManager::new(test_config(&temp.path().join("downloads")));
    let bytes = sample.torrent_bytes_with_trackers(&[&first.url(), &second.url()]);
    let id = manager
        .add_file(bytes, None)
        .await
        .expect("торрент с двумя трекерами должен добавиться");

    let failed = wait_for(
        &manager,
        id,
        Duration::from_secs(20),
        "все трекеры недоступны — торрент в Error",
        |item| item.state == TorrentState::Error,
    )
    .await;
    let message = failed.error.clone().unwrap_or_default();
    assert!(
        message.contains("все трекеры недоступны"),
        "ожидалась общая причина, получено «{message}»"
    );
    assert!(failed
        .tracker_status
        .iter()
        .all(|status| status.state == TrackerHealthState::Error));
    manager.shutdown().await;
}
