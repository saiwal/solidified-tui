//! Against a real hub (ddev). Ignored by default; run with
//! `HZ_USER=… HZ_PASS=… cargo test -p solidified-dav --test live -- --ignored`
//! (optionally `HZ_HUB=https://…`). Works only inside `utsukta-dav-test/`, which
//! it deletes at the end. Use a throwaway channel.

use std::sync::Arc;

use solidified_api::{Credentials, Hub, SessionAuth, http_client};
use solidified_dav::{Dav, DavError, Depth};

#[tokio::test]
#[ignore]
async fn every_method_against_a_real_hub() {
    let (Ok(user), Ok(pass)) = (std::env::var("HZ_USER"), std::env::var("HZ_PASS")) else {
        panic!("set HZ_USER and HZ_PASS");
    };
    let hub =
        Hub::parse(&std::env::var("HZ_HUB").unwrap_or("https://hz-ddev.ddev.site".into())).unwrap();
    let http = http_client().unwrap();
    let creds = Credentials {
        username: user,
        password: pass,
    };
    let (auth, nick) = SessionAuth::login(http.clone(), hub.clone(), creds)
        .await
        .unwrap();
    let dav = Dav::new(
        Arc::new(solidified_api::Client::new(http, hub, auth)),
        &nick,
    );

    let tmp = std::env::temp_dir().join(format!("solidified-tui-dav-live-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let src = tmp.join("src.bin");
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &data).unwrap();

    let d = "utsukta-dav-test";
    dav.delete(d, true).await.unwrap(); // leftovers from an aborted run
    dav.mkcol(d).await.unwrap();
    dav.mkcol(d).await.unwrap(); // exists: fine
    dav.mkcol(&format!("{d}/sub dir")).await.unwrap();

    let f = format!("{d}/sub dir/Ünïcödé file.bin");
    dav.put_file(&f, &src, true).await.unwrap();
    assert!(matches!(
        dav.put_file(&f, &src, true).await,
        Err(DavError::Precondition)
    ));
    dav.put_file(&f, &src, false).await.unwrap(); // overwrite allowed

    let e = dav.stat(&f).await.unwrap().expect("exists");
    assert_eq!(e.size, data.len() as u64);
    assert!(!e.is_dir && e.etag.is_some() && e.mtime.is_some());
    assert!(dav.stat(&format!("{d}/nope.txt")).await.unwrap().is_none());

    // Full download, then a resume from the middle.
    let out_path = tmp.join("out.bin");
    let mut out = tokio::fs::File::create(&out_path).await.unwrap();
    assert_eq!(
        dav.get_to(&f, 0, &mut out).await.unwrap(),
        data.len() as u64
    );
    assert_eq!(std::fs::read(&out_path).unwrap(), data);
    std::fs::write(&out_path, &data[..1000]).unwrap();
    let mut out = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&out_path)
        .await
        .unwrap();
    dav.get_to(&f, 1000, &mut out).await.unwrap();
    assert_eq!(
        std::fs::read(&out_path).unwrap(),
        data,
        "resumed download is byte-identical"
    );

    let all = dav.list(d, Depth::Infinity).await.unwrap();
    let paths: Vec<_> = all.iter().map(|e| e.path.as_str()).collect();
    assert!(
        paths.contains(&f.as_str()) && paths.contains(&"utsukta-dav-test/sub dir"),
        "{paths:?}"
    );

    // Rename within a folder; no overwrite of an existing name.
    let g = format!("{d}/sub dir/renamed.bin");
    dav.rename(&f, &g, false).await.unwrap();
    assert!(dav.stat(&f).await.unwrap().is_none());
    assert_eq!(dav.stat(&g).await.unwrap().unwrap().size, data.len() as u64);
    dav.put_file(&f, &src, true).await.unwrap();
    let r = dav.rename(&f, &g, false).await;
    assert!(
        matches!(r, Err(DavError::Precondition)),
        "no overwrite: {r:?}"
    );
    // Across folders the server would ignore the name: refused client-side.
    let r = dav.rename(&f, &format!("{d}/elsewhere.bin"), false).await;
    assert!(
        matches!(r, Err(DavError::Status { status: 400, .. })),
        "{r:?}"
    );

    dav.delete(d, true).await.unwrap();
    assert!(dav.stat(d).await.unwrap().is_none());
    std::fs::remove_dir_all(tmp).unwrap();
}
