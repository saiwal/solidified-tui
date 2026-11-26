//! Full sync passes against a real hub (ddev). Ignored by default; run with
//! `HZ_USER=… HZ_PASS=… cargo test -p solidified-dav --test live_sync -- --ignored`.
//! Works only in the remote folder `utsukta-sync-test/` (deleted at the start
//! and end) and a temp local folder. Use a throwaway channel.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use solidified_api::{Credentials, Hub, SessionAuth, http_client};
use solidified_dav::{Dav, Options, Report, Root, sync_root};
use solidified_store::Store;

const REMOTE: &str = "utsukta-sync-test";

struct T {
    dav: Dav<SessionAuth>,
    store: Store,
    root: Root,
    tmp: PathBuf,
}

impl T {
    async fn pass(&self, confirm_deletes: bool) -> Report {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let r = sync_root(
            &self.dav,
            &self.store,
            &self.root,
            Options {
                confirm_deletes,
                now,
            },
        )
        .await;
        eprintln!("pass: {}", r.summary());
        r
    }

    fn local(&self, rel: &str) -> PathBuf {
        self.root.local.join(rel)
    }

    async fn put_remote(&self, rel: &str, content: &str) {
        let f = self.tmp.join("upload.tmp");
        std::fs::write(&f, content).unwrap();
        self.dav
            .put_file(&format!("{REMOTE}/{rel}"), &f, false)
            .await
            .unwrap();
    }

    async fn read_remote(&self, rel: &str) -> String {
        let p = self.tmp.join("download.tmp");
        let mut f = tokio::fs::File::create(&p).await.unwrap();
        self.dav
            .get_to(&format!("{REMOTE}/{rel}"), 0, &mut f)
            .await
            .unwrap();
        std::fs::read_to_string(&p).unwrap()
    }

    async fn remote_exists(&self, rel: &str) -> bool {
        self.dav
            .stat(&format!("{REMOTE}/{rel}"))
            .await
            .unwrap()
            .is_some()
    }
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

/// Hubzilla's mtimes have 1-second resolution: wait so a change is visible.
async fn tick() {
    tokio::time::sleep(Duration::from_millis(1100)).await;
}

#[tokio::test]
#[ignore]
async fn full_sync_scenarios_against_a_real_hub() {
    let (Ok(user), Ok(pass)) = (std::env::var("HZ_USER"), std::env::var("HZ_PASS")) else {
        panic!("set HZ_USER and HZ_PASS");
    };
    let hub =
        Hub::parse(&std::env::var("HZ_HUB").unwrap_or("https://hz-ddev.ddev.site".into())).unwrap();
    let http = http_client().unwrap();
    let (auth, nick) = SessionAuth::login(
        http.clone(),
        hub.clone(),
        Credentials {
            username: user,
            password: pass,
        },
    )
    .await
    .unwrap();
    let dav = Dav::new(
        Arc::new(solidified_api::Client::new(http, hub, auth)),
        &nick,
    );
    dav.delete(REMOTE, true).await.unwrap();

    let tmp = std::env::temp_dir().join(format!("solidified-tui-live-sync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let local = tmp.join("local");
    std::fs::create_dir_all(local.join("sub")).unwrap();
    std::fs::write(local.join("a.txt"), "a v1").unwrap();
    std::fs::write(local.join("sub/b.txt"), "b v1").unwrap();
    let t = T {
        dav,
        store: Store::open_in_memory().unwrap(),
        root: Root {
            id: "live".into(),
            local,
            remote: REMOTE.into(),
            trash: tmp.join("trash"),
            host: "testhost".into(),
        },
        tmp: tmp.clone(),
    };

    // 1. First pass: the remote folder is created and everything uploaded.
    let r = t.pass(false).await;
    assert_eq!(
        (r.uploaded, r.dirs, r.errors, r.aborted.clone()),
        (2, 1, 0, None),
        "{r:?}"
    );
    assert_eq!(t.read_remote("sub/b.txt").await, "b v1");

    // 2. Nothing changed: nothing to do.
    let r = t.pass(false).await;
    assert_eq!(r.summary(), "up to date", "{r:?}");

    // 3. Changed on the hub → downloaded; changed locally → uploaded.
    tick().await;
    t.put_remote("sub/b.txt", "b v2 from the hub").await;
    std::fs::write(t.local("a.txt"), "a v2 local edit").unwrap();
    let r = t.pass(false).await;
    assert_eq!((r.downloaded, r.uploaded, r.errors), (1, 1, 0), "{r:?}");
    assert_eq!(read(&t.local("sub/b.txt")), "b v2 from the hub");
    assert_eq!(t.read_remote("a.txt").await, "a v2 local edit");
    assert_eq!(t.pass(false).await.summary(), "up to date");

    // 4. Changed on both sides → conflict: the hub's version keeps the name,
    //    ours becomes a conflict copy on both sides. Nothing is lost.
    tick().await;
    t.put_remote("a.txt", "a v3 hub side").await;
    std::fs::write(t.local("a.txt"), "a v3 my side!").unwrap();
    let r = t.pass(false).await;
    assert_eq!((r.conflicts, r.errors), (1, 0), "{r:?}");
    assert_eq!(read(&t.local("a.txt")), "a v3 hub side");
    let copy = std::fs::read_dir(&t.root.local)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().into_string().unwrap())
        .find(|n| n.starts_with("a (conflict testhost "))
        .expect("conflict copy exists locally");
    assert_eq!(read(&t.local(&copy)), "a v3 my side!");
    assert_eq!(t.read_remote(&copy).await, "a v3 my side!");
    assert_eq!(t.pass(false).await.summary(), "up to date");

    // 5. Deleted on the hub → moved to the local trash, not unlinked.
    t.dav
        .delete(&format!("{REMOTE}/sub/b.txt"), false)
        .await
        .unwrap();
    let r = t.pass(false).await;
    assert_eq!((r.trashed, r.errors), (1, 0), "{r:?}");
    assert!(!t.local("sub/b.txt").exists());
    let day = solidified_dav::date(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64,
    );
    assert_eq!(
        read(&t.root.trash.join(&day).join("sub/b.txt")),
        "b v2 from the hub"
    );

    //    Deleted locally → deleted on the hub.
    std::fs::remove_file(t.local(&copy)).unwrap();
    let r = t.pass(false).await;
    assert_eq!((r.remote_deleted, r.errors), (1, 0), "{r:?}");
    assert!(!t.remote_exists(&copy).await);

    // 6. Many files, then the local folder empties (unmounted drive): stop.
    for i in 0..12 {
        std::fs::write(t.local(&format!("f{i}.txt")), format!("file {i}")).unwrap();
    }
    let r = t.pass(false).await;
    assert_eq!((r.uploaded, r.errors), (12, 0), "{r:?}");
    let moved = tmp.join("moved-away");
    std::fs::rename(&t.root.local, &moved).unwrap();
    std::fs::create_dir_all(&t.root.local).unwrap();
    let r = t.pass(false).await;
    assert!(
        r.aborted.as_deref().is_some_and(|a| a.contains("empty")),
        "{r:?}"
    );
    assert!(
        t.remote_exists("f0.txt").await,
        "nothing deleted on the hub"
    );
    std::fs::remove_dir_all(&t.root.local).unwrap();
    std::fs::rename(&moved, &t.root.local).unwrap();
    assert_eq!(t.pass(false).await.summary(), "up to date");

    // 7. Mass delete on the hub: held until confirmed, then trashed.
    for i in 0..8 {
        t.dav
            .delete(&format!("{REMOTE}/f{i}.txt"), false)
            .await
            .unwrap();
    }
    let r = t.pass(false).await;
    assert_eq!((r.held_deletes, r.trashed), (8, 0), "{r:?}");
    assert!(
        t.local("f0.txt").exists(),
        "held deletes leave local files alone"
    );
    let r = t.pass(true).await;
    assert_eq!((r.trashed, r.held_deletes), (8, 0), "{r:?}");
    assert!(!t.local("f0.txt").exists() && t.root.trash.join(&day).join("f0.txt").exists());

    t.dav.delete(REMOTE, true).await.unwrap();
    std::fs::remove_dir_all(tmp).unwrap();
}
