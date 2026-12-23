//! Music that appears in a watched folder is indexed, and music that goes away is dropped, with no
//! scan asked for. A real folder and the operating system's own notifications, because what each
//! system reports for a new or deleted file is exactly what changes between versions of `notify`.

use std::path::Path;
use std::time::Duration;

use chordia_library::embedded;

/// Files known to be on disk. A deleted file's track row stays until a later prune.
async fn files(server: &embedded::Embedded) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM file_paths")
        .fetch_one(&server.state.db)
        .await
        .expect("query")
}

/// Poll rather than sleep: a busy machine needs longer, and a quick one should not wait.
async fn reaches(server: &embedded::Embedded, want: i64, tries: u32) -> bool {
    for _ in 0..tries {
        if files(server).await == want {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn new_and_deleted_music_is_noticed_without_a_scan() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music = dir.path().join("Music");
    let album = music.join("Album");
    std::fs::create_dir_all(&album).expect("music dir");

    let server = embedded::run(dir.path().join("data"))
        .await
        .expect("embedded library starts");
    embedded::add_folder(&server.state, "Music", &music)
        .await
        .expect("folder is added");
    // The first scan and the watcher both start in the background. The folder is still empty, so once
    // this has passed only the watcher can find the file below.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(files(&server).await, 0);

    let track = album.join("tiny.flac");
    let mut noticed = false;
    for _ in 0..5 {
        // Written again each time round, in case a busy machine had not started watching yet.
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/tiny.flac"),
            &track,
        )
        .expect("fixture");
        noticed = reaches(&server, 1, 60).await;
        if noticed {
            break;
        }
    }
    assert!(noticed, "a new file in a subfolder was not indexed");

    std::fs::remove_file(&track).expect("delete");
    assert!(
        reaches(&server, 0, 200).await,
        "a deleted file is still listed"
    );
}
