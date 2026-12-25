use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crossbeam_channel::unbounded;
use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use tar::{Builder as TarBuilder, Header as TarHeader};
use tempfile::TempDir;
use tiny_http::{Header, Response, Server, StatusCode};

use vm_init::events::AppEvent;
use vm_init::forge::{
    latest_release_page_url, normalize_forge_url, release_download_url, ChecksumOutcome,
    ForgeClient, ForgeError, ForgeKind,
};
use vm_init::layout::{Layout, ManagedMeta, MANAGED_META_FILE};
use vm_init::runtime::{Cancellation, EnvConfig, Redactor};
use vm_init::update::{
    check_passive_notice, install_self_if_standalone, release_asset_name, run_update,
    InstallOutcome, UpdateAction, UpdateError,
};

static ENV_MUTEX: Mutex<()> = Mutex::new(());

fn fast_env() -> EnvConfig {
    let mut vars = BTreeMap::new();
    vars.insert("VM_INIT_RETRIES".to_string(), "3".to_string());
    vars.insert("VM_INIT_RETRY_DELAY".to_string(), "0".to_string());
    vars.insert("VM_INIT_CURL_CONNECT_TIMEOUT".to_string(), "2".to_string());
    vars.insert("VM_INIT_CURL_MAX_TIME".to_string(), "5".to_string());
    EnvConfig::from_map(&vars).expect("fast env must parse")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn make_header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid HTTP header")
}

struct MockServer {
    base_url: String,
    handle: Option<thread::JoinHandle<()>>,
    done: Arc<std::sync::atomic::AtomicBool>,
}

impl MockServer {
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(tiny_http::Request) + Send + 'static,
    {
        let server = Server::http("127.0.0.1:0").expect("bind tiny_http");
        let addr = server.server_addr().to_ip().expect("tcp socket addr");
        let base_url = format!("http://{addr}");
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = done.clone();
        let handle = thread::spawn(move || {
            while !done_flag.load(Ordering::Acquire) {
                match server.recv_timeout(Duration::from_millis(50)) {
                    Ok(Some(req)) => handler(req),
                    Ok(None) => continue,
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url,
            handle: Some(handle),
            done,
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn stub_vm_init_script(version: &str) -> Vec<u8> {
    format!(
        "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'vm-init {version}'; exit 0 ;;\n  --help) echo 'vm-init help'; exit 0 ;;\n  *) exit 0 ;;\nesac\n"
    )
    .into_bytes()
}

fn write_executable(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
}

fn run_stub_version(path: &Path) -> String {
    let mut attempt = 0u32;
    let out = loop {
        match std::process::Command::new(path).arg("--version").output() {
            Ok(out) => break out,
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempt < 8 => {
                attempt += 1;
                thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
            }
            Err(err) => panic!("run stub --version: {err}"),
        }
    };
    assert!(out.status.success(), "stub failed: {:?}", out);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn make_layout(root: &Path) -> Layout {
    let prefix = root.join("opt/vm-init");
    let bin_dir = root.join("usr/local/bin");
    Layout::new(prefix, bin_dir, false, None)
}

#[test]
fn forge_url_normalization_handles_github_forgejo_ports_and_subpaths() {
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());

    assert_eq!(
        normalize_forge_url("https://github.com/").expect("github"),
        "https://github.com"
    );
    assert_eq!(
        normalize_forge_url("https://GitHub.COM///").expect("github upper"),
        "https://github.com"
    );
    assert_eq!(
        normalize_forge_url("https://codeberg.org").expect("codeberg"),
        "https://codeberg.org"
    );
    assert_eq!(
        normalize_forge_url("https://git.internal:3000/forge/").expect("subpath"),
        "https://git.internal:3000/forge"
    );
    assert!(normalize_forge_url("ftp://example.com").is_err());
    assert!(normalize_forge_url("https://example.com/forge?x=1").is_err());
    assert!(normalize_forge_url("https://example.com/forge#frag").is_err());
    assert!(normalize_forge_url("not-a-url").is_err());

    assert_eq!(
        latest_release_page_url("https://github.com/", "wagga40/vm-init").expect("gh latest"),
        "https://github.com/wagga40/vm-init/releases/latest"
    );
    assert_eq!(
        release_download_url(
            "https://git.internal:3000/forge/",
            "team/vm-init",
            "v2.1.0",
            "vm-init-linux-amd64"
        )
        .expect("forgejo dl"),
        "https://git.internal:3000/forge/team/vm-init/releases/download/v2.1.0/vm-init-linux-amd64"
    );
    assert_eq!(
        client
            .latest_release_api_url("https://github.com/", "wagga40/vm-init")
            .expect("gh api"),
        "https://api.github.com/repos/wagga40/vm-init/releases/latest"
    );
    assert_eq!(
        client
            .latest_release_api_url("https://codeberg.org", "org/app")
            .expect("codeberg api"),
        "https://codeberg.org/api/v1/repos/org/app/releases/latest"
    );
    assert_eq!(
        client
            .latest_release_api_url("https://git.internal:3000/forge/", "org/app")
            .expect("forgejo subpath api"),
        "https://git.internal:3000/forge/api/v1/repos/org/app/releases/latest"
    );
    assert!(release_download_url("https://github.com", "../bad", "v1.0.0", "bin").is_err());
}

#[test]
fn forge_client_private_repo_token_fallback_strips_auth_on_cross_host_redirect() {
    let seen_cdn_auth: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cdn_auth_clone = seen_cdn_auth.clone();
    let payload = b"private-release-binary-bytes".to_vec();
    let payload_cdn = payload.clone();
    let cdn_server = MockServer::spawn(move |req| {
        let auth = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Authorization"))
            .map(|h| h.value.as_str().to_string());
        cdn_auth_clone.lock().expect("lock").push(auth);
        let resp = Response::from_data(payload_cdn.clone())
            .with_status_code(StatusCode(200))
            .with_header(make_header(
                "Content-Length",
                &payload_cdn.len().to_string(),
            ));
        let _ = req.respond(resp);
    });
    let cdn_url = cdn_server.base_url.clone();

    type AuthLog = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let seen_forge_auth: AuthLog = Arc::new(Mutex::new(Vec::new()));
    let forge_auth_clone = seen_forge_auth.clone();
    let forge_server_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let forge_holder_clone = forge_server_holder.clone();
    let forge_server = MockServer::spawn(move |req| {
        let path = req.url().to_string();
        let auth = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Authorization"))
            .map(|h| h.value.as_str().to_string());
        forge_auth_clone
            .lock()
            .expect("lock")
            .push((path.clone(), auth.clone()));
        let self_base = forge_holder_clone.lock().expect("lock").clone();

        if path == "/org/private/releases/download/v2.1.0/tool" {
            // Direct public download fails with 404 (or 401)
            let _ = req.respond(Response::empty(StatusCode(404)));
        } else if path == "/api/v1/repos/org/private/releases/tags/v2.1.0" {
            if auth.as_deref() == Some("token fj-secret") {
                let body = format!(
                    r#"{{"tag_name":"v2.1.0","assets":[{{"name":"tool","browser_download_url":"{self_base}/api/v1/repos/org/private/assets/99"}}]}}"#
                );
                let _ = req.respond(
                    Response::from_string(body)
                        .with_header(make_header("Content-Type", "application/json")),
                );
            } else {
                let _ = req.respond(Response::empty(StatusCode(401)));
            }
        } else if path == "/api/v1/repos/org/private/assets/99" {
            if auth.as_deref() == Some("token fj-secret") {
                let _ = req.respond(Response::empty(StatusCode(302)).with_header(make_header(
                    "Location",
                    &format!("{self_base}/same-host/99"),
                )));
            } else {
                let _ = req.respond(Response::empty(StatusCode(401)));
            }
        } else if path == "/same-host/99" {
            // Same-origin redirect keeps auth; next hop redirects cross-host (different port)
            if auth.as_deref() == Some("token fj-secret") {
                let _ = req.respond(
                    Response::empty(StatusCode(302))
                        .with_header(make_header("Location", &format!("{cdn_url}/blob/tool"))),
                );
            } else {
                let _ = req.respond(Response::empty(StatusCode(403)));
            }
        } else if path == "/repos/org/private/releases/tags/v2.1.0" {
            if auth.as_deref() == Some("Bearer gh-secret") {
                let body = format!(
                    r#"{{"tag_name":"v2.1.0","assets":[{{"name":"tool","url":"{self_base}/repos/org/private/releases/assets/77","browser_download_url":"{self_base}/org/private/releases/download/v2.1.0/tool"}}]}}"#
                );
                let _ = req.respond(
                    Response::from_string(body)
                        .with_header(make_header("Content-Type", "application/json")),
                );
            } else {
                let _ = req.respond(Response::empty(StatusCode(401)));
            }
        } else if path == "/repos/org/private/releases/assets/77" {
            let accept = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Accept"))
                .map(|h| h.value.as_str().to_string());
            if auth.as_deref() == Some("Bearer gh-secret")
                && accept.as_deref() == Some("application/octet-stream")
            {
                let _ = req.respond(
                    Response::empty(StatusCode(302))
                        .with_header(make_header("Location", &format!("{cdn_url}/gh-blob/tool"))),
                );
            } else {
                let _ = req.respond(Response::empty(StatusCode(400)));
            }
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });
    *forge_server_holder.lock().expect("lock") = forge_server.base_url.clone();

    let tmp = TempDir::new().expect("tempdir");

    // 1. Forgejo token fallback: direct 404 -> API -> same-host 302 (keeps auth) -> cross-port 302 (strips auth)
    let fj_client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default())
        .with_tokens(Some("gh-secret".to_string()), Some("fj-secret".to_string()));
    let fj_dest = tmp.path().join("fj-tool");
    let fj_stats = fj_client
        .download_release_asset(
            &forge_server.base_url,
            "org/private",
            "v2.1.0",
            "tool",
            &fj_dest,
            "tool",
        )
        .expect("forgejo private fallback should succeed");
    assert_eq!(fj_stats.bytes, payload.len() as u64);
    assert_eq!(fs::read(&fj_dest).expect("read"), payload);

    // 2. GitHub token fallback: direct 404 -> API with Bearer + Accept: application/octet-stream -> cross-host 302 (strips auth)
    let gh_client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default())
        .with_tokens(Some("gh-secret".to_string()), None)
        .with_forge_kind_override(ForgeKind::GitHub)
        .with_github_api_base(&forge_server.base_url);
    let gh_dest = tmp.path().join("gh-tool");
    let gh_stats = gh_client
        .download_release_asset(
            &forge_server.base_url,
            "org/private",
            "v2.1.0",
            "tool",
            &gh_dest,
            "tool",
        )
        .expect("github private fallback should succeed");
    assert_eq!(gh_stats.bytes, payload.len() as u64);
    assert_eq!(fs::read(&gh_dest).expect("read"), payload);

    // Confirm CDN NEVER received an Authorization header on either cross-host redirect
    let cdn_auths = seen_cdn_auth.lock().expect("lock").clone();
    assert_eq!(cdn_auths.len(), 2);
    assert!(
        cdn_auths.iter().all(Option::is_none),
        "Authorization leaked cross-host: {cdn_auths:?}"
    );

    // Confirm Forgejo never saw GH_TOKEN on the direct download attempt
    let forge_auths = seen_forge_auth.lock().expect("lock").clone();
    for (path, auth) in &forge_auths {
        if path.starts_with("/org/private/releases/download/") {
            assert_eq!(
                auth, &None,
                "Direct unauthenticated probe sent auth header: {path} -> {auth:?}"
            );
        }
    }

    // 3. GH_TOKEN alone must NOT be sent to a Forgejo server
    let leak_guard_client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default())
        .with_tokens(Some("gh-secret".to_string()), None);
    let err = leak_guard_client.latest_release_api(&forge_server.base_url, "org/private");
    assert!(err.is_err(), "Forgejo without FORGEJO_TOKEN must fail 401");
    let last_api_auth = seen_forge_auth
        .lock()
        .expect("lock")
        .iter()
        .rfind(|(p, _)| p == "/api/v1/repos/org/private/releases/latest")
        .and_then(|(_, a)| a.clone());
    assert_eq!(
        last_api_auth, None,
        "GH_TOKEN leaked to Forgejo host: {last_api_auth:?}"
    );
}

#[test]
fn forge_client_resolves_redirect_retries_transient_500_and_trips_rate_limit_breaker() {
    let flaky_hits = Arc::new(AtomicUsize::new(0));
    let flaky_hits_srv = flaky_hits.clone();
    let api_hits = Arc::new(AtomicUsize::new(0));
    let api_hits_srv = api_hits.clone();
    let server = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        if url == "/owner/repo/releases/latest" {
            let _ = req.respond(
                Response::empty(StatusCode(302))
                    .with_header(make_header("Location", "/owner/repo/releases/tag/v2.1.0")),
            );
        } else if url == "/owner/repo/releases/tag/v2.1.0" {
            let _ = req.respond(Response::from_string("ok"));
        } else if url == "/flaky/asset" {
            let attempt = flaky_hits_srv.fetch_add(1, Ordering::SeqCst);
            if attempt < 2 {
                let _ = req.respond(Response::empty(StatusCode(500)));
            } else {
                let body = b"recovered-payload".to_vec();
                let _ = req.respond(
                    Response::from_data(body.clone())
                        .with_header(make_header("Content-Length", &body.len().to_string())),
                );
            }
        } else if url == "/api/v1/repos/limited/repo/releases/latest" {
            api_hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = req.respond(
                Response::empty(StatusCode(429)).with_header(make_header("Retry-After", "60")),
            );
        } else if url == "/api/v1/repos/exhausted/repo/releases/latest" {
            api_hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = req.respond(
                Response::empty(StatusCode(403))
                    .with_header(make_header("X-RateLimit-Remaining", "0")),
            );
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });

    let (tx, rx) = unbounded();
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default())
        .with_events(tx)
        .with_user_agent("vm-init/2.0.0-test");

    // 1. Redirect discovery
    let tag = client
        .latest_tag_via_redirect(&server.base_url, "owner/repo", Duration::from_secs(4))
        .expect("redirect tag");
    assert_eq!(tag, "v2.1.0");

    // 2. Retry transient 500s + emit Progress event on download
    let tmp = TempDir::new().expect("tempdir");
    let dest = tmp.path().join("asset.bin");
    let stats = client
        .download_to_file(&format!("{}/flaky/asset", server.base_url), &dest, "asset")
        .expect("should recover after two 500s");
    assert_eq!(flaky_hits.load(Ordering::SeqCst), 3);
    assert_eq!(stats.bytes, b"recovered-payload".len() as u64);
    assert_eq!(fs::read(&dest).expect("read"), b"recovered-payload");
    let events: Vec<AppEvent> = rx.try_iter().collect();
    assert!(
        events.iter().any(|e| matches!(
            e,
            AppEvent::Progress { update, .. }
                if update.bytes_done == Some(b"recovered-payload".len() as u64)
                    && update.bytes_total == Some(b"recovered-payload".len() as u64)
        )),
        "expected progress event, got {events:?}"
    );

    // 3. HTTP 429 trips circuit breaker; subsequent API call fails fast with zero network traffic
    let first = client.latest_release_api(&server.base_url, "limited/repo");
    assert!(matches!(first, Err(ForgeError::RateLimited { .. })));
    assert!(client.is_rate_limited());
    assert_eq!(api_hits.load(Ordering::SeqCst), 1);

    let second = client.latest_release_api(&server.base_url, "other/repo");
    assert!(matches!(second, Err(ForgeError::RateLimited { .. })));
    assert_eq!(
        api_hits.load(Ordering::SeqCst),
        1,
        "circuit breaker must prevent subsequent API calls"
    );

    // 4. Separate client: HTTP 403 + X-RateLimit-Remaining: 0 also trips circuit breaker
    let client2 = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());
    let third = client2.latest_release_api(&server.base_url, "exhausted/repo");
    assert!(matches!(third, Err(ForgeError::RateLimited { .. })));
    assert!(client2.is_rate_limited());
    let fourth = client2.latest_release_api(&server.base_url, "owner/repo");
    assert!(matches!(fourth, Err(ForgeError::RateLimited { .. })));
    assert_eq!(api_hits.load(Ordering::SeqCst), 2);
}

#[test]
fn forge_client_verifies_sha256_and_extracts_tarball_binary() {
    let data = b"hello release archive payload".to_vec();
    let hash = sha256_hex(&data);
    let gnu = format!("{hash}  vm-init-linux-amd64\n");
    let bsd = format!("{hash} *vm-init-linux-amd64\n");
    let plain = format!("{hash}\n");
    let wrong = format!("{}  vm-init-linux-amd64\n", "0".repeat(64));

    let server = MockServer::spawn(move |req| match req.url() {
        "/gnu.sha256" => {
            let _ = req.respond(Response::from_string(gnu.clone()));
        }
        "/bsd.sha256" => {
            let _ = req.respond(Response::from_string(bsd.clone()));
        }
        "/plain.sha256" => {
            let _ = req.respond(Response::from_string(plain.clone()));
        }
        "/wrong.sha256" => {
            let _ = req.respond(Response::from_string(wrong.clone()));
        }
        "/garbage.sha256" => {
            let _ = req.respond(Response::from_string("not-a-hash\n"));
        }
        _ => {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });

    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("vm-init-linux-amd64");
    fs::write(&file, &data).expect("write data");
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());

    for path in ["/gnu.sha256", "/bsd.sha256", "/plain.sha256"] {
        let outcome = client
            .verify_sha256_from_url(&file, &format!("{}{path}", server.base_url))
            .expect("valid checksum");
        assert_eq!(
            outcome,
            ChecksumOutcome::Verified {
                expected: hash.clone(),
                actual: hash.clone(),
            }
        );
    }

    assert!(matches!(
        client.verify_sha256_from_url(&file, &format!("{}/wrong.sha256", server.base_url)),
        Err(ForgeError::ChecksumMismatch { .. })
    ));
    assert!(matches!(
        client.verify_sha256_from_url(&file, &format!("{}/garbage.sha256", server.base_url)),
        Err(ForgeError::InvalidChecksum(_))
    ));
    assert!(matches!(
        client.verify_sha256_from_url(&file, &format!("{}/missing.sha256", server.base_url)),
        Ok(ChecksumOutcome::Missing { .. })
    ));

    // Create a tar.gz containing a nested binary
    let archive = tmp.path().join("tool.tar.gz");
    {
        let tar_file = File::create(&archive).expect("create tarball");
        let encoder = GzEncoder::new(tar_file, Compression::default());
        let mut tar = TarBuilder::new(encoder);
        let bin_bytes = b"#!/bin/sh\necho ok\n";
        let mut header = TarHeader::new_gnu();
        header.set_size(bin_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "tool-1.0/mytool", &bin_bytes[..])
            .expect("append binary");
        tar.finish().expect("finish tar");
    }

    let extracted = tmp.path().join("extracted-mytool");
    client
        .extract_tar_gz_binary(&archive, "mytool", &extracted)
        .expect("extract binary");
    assert_eq!(fs::read(&extracted).expect("read"), b"#!/bin/sh\necho ok\n");
    let mode = fs::metadata(&extracted).expect("meta").permissions().mode();
    assert_eq!(mode & 0o111, 0o111, "extracted binary must be executable");

    // Reject traversal tar entry using raw USTAR header so extract_tar_gz_binary parses `..`
    let bad_archive = tmp.path().join("bad.tar.gz");
    {
        let body = b"evil";
        let mut header = [0u8; 512];
        let entry_name = b"sub/../mytool";
        header[..entry_name.len()].copy_from_slice(entry_name);
        header[100..108].copy_from_slice(b"0000755\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_field = format!("{:011o}\0", body.len());
        header[124..136].copy_from_slice(size_field.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let checksum_field = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_field.as_bytes());

        let mut data_block = [0u8; 512];
        data_block[..body.len()].copy_from_slice(body);

        let tar_file = File::create(&bad_archive).expect("create bad tarball");
        let mut encoder = GzEncoder::new(tar_file, Compression::default());
        encoder.write_all(&header).expect("write ustar header");
        encoder.write_all(&data_block).expect("write body block");
        encoder.write_all(&[0u8; 1024]).expect("write tar trailer");
        encoder.finish().expect("finish gzip");
    }
    let bad_dest = tmp.path().join("should-not-exist");
    let bad_err = client
        .extract_tar_gz_binary(&bad_archive, "mytool", &bad_dest)
        .expect_err("traversal entry must be rejected");
    assert!(
        matches!(&bad_err, ForgeError::Archive(msg) if msg.contains("unsafe path")),
        "expected unsafe path error, got: {bad_err:?}"
    );
    assert!(!bad_dest.exists());
}

#[test]
fn self_update_managed_install_validates_swaps_and_rolls_back_offline() {
    let tmp = TempDir::new().expect("tempdir");
    let layout = make_layout(tmp.path());
    let asset_name = release_asset_name().expect("supported arch");
    let v21_bytes = stub_vm_init_script("2.1.0");
    let v21_hash = sha256_hex(&v21_bytes);
    let dl_path = format!("/wagga40/vm-init/releases/download/v2.1.0/{asset_name}");
    let sha_path = format!("{dl_path}.sha256");

    let v21_srv = v21_bytes.clone();
    let sha_srv = format!("{v21_hash}  {asset_name}\n");
    let server = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        if url == "/wagga40/vm-init/releases/latest" {
            let _ = req.respond(Response::empty(StatusCode(302)).with_header(make_header(
                "Location",
                "/wagga40/vm-init/releases/tag/v2.1.0",
            )));
        } else if url == "/wagga40/vm-init/releases/tag/v2.1.0" {
            let _ = req.respond(Response::from_string("ok"));
        } else if url == dl_path {
            let _ = req.respond(
                Response::from_data(v21_srv.clone())
                    .with_header(make_header("Content-Length", &v21_srv.len().to_string())),
            );
        } else if url == sha_path {
            let _ = req.respond(Response::from_string(sha_srv.clone()));
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });

    // Seed a managed v2.0.0 install plus legacy v1 leftovers to verify retirement
    let managed_bin = layout.prefix.join("bin/vm-init");
    write_executable(&managed_bin, &stub_vm_init_script("2.0.0"));
    write_executable(&layout.prefix.join("bin/yq"), b"#!/bin/sh\n");
    fs::create_dir_all(layout.prefix.join("app")).expect("legacy app");
    fs::write(layout.prefix.join("app/vm-init.sh"), b"legacy").expect("legacy script");
    fs::create_dir_all(layout.prefix.join(".app-previous")).expect("legacy app previous");
    fs::create_dir_all(&layout.config_dir).expect("config dir");
    fs::write(layout.config_dir.join("vm-init.yml"), b"users: []\n").expect("config");
    fs::create_dir_all(&layout.state_dir).expect("state dir");
    fs::write(layout.state_file.clone(), b"ok=1\n").expect("state");
    fs::create_dir_all(&layout.log_dir).expect("log dir");
    fs::write(layout.log_dir.join("vm-init.log"), b"log\n").expect("log");

    ManagedMeta {
        bin_dir: layout.bin_dir.clone(),
        no_symlink: false,
        forge_url: server.base_url.clone(),
        repo: "wagga40/vm-init".to_string(),
    }
    .write_to(&layout.prefix)
    .expect("write managed meta");

    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());

    // Passive notice check (guarded against env var races)
    {
        let _guard = ENV_MUTEX.lock().expect("env lock");
        std::env::remove_var("VM_INIT_UPDATE_CHECK");
        std::env::remove_var("VM_INIT_UPDATE_LATEST_OVERRIDE");
        let notice = check_passive_notice(&layout, &client, "2.0.0", None)
            .expect("passive notice should detect 2.1.0");
        assert_eq!(notice.latest_version, "2.1.0");
        assert_eq!(notice.current_version, "2.0.0");
    }

    // --check does not modify the installed binary
    run_update(
        &layout,
        &client,
        UpdateAction::Check,
        &managed_bin,
        "2.0.0",
        None,
    )
    .expect("update --check");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // Apply update: swaps binary, creates .bin-previous, retires v1 artifacts, keeps config/state/logs
    run_update(
        &layout,
        &client,
        UpdateAction::Apply,
        &managed_bin,
        "2.0.0",
        None,
    )
    .expect("update apply");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.1.0");
    let previous = layout.prefix.join(".bin-previous");
    assert!(previous.is_file(), ".bin-previous backup must exist");
    assert_eq!(run_stub_version(&previous), "vm-init 2.0.0");
    assert!(!layout.prefix.join("app").exists(), "legacy app retired");
    assert!(
        !layout.prefix.join(".app-previous").exists(),
        "legacy .app-previous retired"
    );
    assert!(
        !layout.prefix.join("bin/yq").exists(),
        "legacy bin/yq retired"
    );
    assert_eq!(
        fs::read_to_string(layout.config_dir.join("vm-init.yml")).expect("config preserved"),
        "users: []\n"
    );
    assert_eq!(
        fs::read_to_string(&layout.state_file).expect("state preserved"),
        "ok=1\n"
    );
    assert_eq!(
        fs::read_to_string(layout.log_dir.join("vm-init.log")).expect("logs preserved"),
        "log\n"
    );

    // Offline rollback works without contacting any server
    let offline_client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());
    run_update(
        &layout,
        &offline_client,
        UpdateAction::Rollback,
        &managed_bin,
        "2.1.0",
        Some(("http://127.0.0.1:1", "wagga40/vm-init")),
    )
    .expect("offline rollback");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");
    assert!(!previous.exists(), ".bin-previous removed after rollback");

    // Standalone mode: when <prefix>/bin/vm-init already exists, install_self_if_standalone skips
    let standalone_exe = tmp.path().join("downloads/vm-init");
    write_executable(&standalone_exe, &stub_vm_init_script("2.0.0"));
    let outcome = install_self_if_standalone(
        &layout,
        &standalone_exe,
        &server.base_url,
        "wagga40/vm-init",
        "2.0.0",
        &Cancellation::new(),
    )
    .expect("standalone check");
    assert_eq!(
        outcome,
        InstallOutcome::SkippedExisting {
            existing: managed_bin.clone()
        }
    );

    // Standalone update updates ONLY the standalone binary using .<filename>.rollback/
    run_update(
        &layout,
        &client,
        UpdateAction::Apply,
        &standalone_exe,
        "2.0.0",
        Some((&server.base_url, "wagga40/vm-init")),
    )
    .expect("standalone update");
    assert_eq!(run_stub_version(&standalone_exe), "vm-init 2.1.0");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");
    let rollback_dir = tmp.path().join("downloads/.vm-init.rollback");
    assert!(rollback_dir.join("managed").is_file());
    assert!(rollback_dir.join("previous").is_file());
    assert_eq!(
        run_stub_version(&rollback_dir.join("previous")),
        "vm-init 2.0.0"
    );

    // Standalone self-install into a fresh prefix copies binary, writes ManagedMeta, and creates symlink
    let fresh_layout = make_layout(&tmp.path().join("fresh"));
    let fresh_outcome = install_self_if_standalone(
        &fresh_layout,
        &standalone_exe,
        &server.base_url,
        "wagga40/vm-init",
        "2.1.0",
        &Cancellation::new(),
    )
    .expect("fresh self-install");
    assert_eq!(
        fresh_outcome,
        InstallOutcome::Installed {
            binary: fresh_layout.prefix.join("bin/vm-init"),
            symlink: Some(fresh_layout.bin_dir.join("vm-init")),
        }
    );
    assert!(fresh_layout.prefix.join(MANAGED_META_FILE).is_file());
    assert_eq!(
        fs::read_link(fresh_layout.bin_dir.join("vm-init")).expect("symlink"),
        fresh_layout.prefix.join("bin/vm-init")
    );
}

#[test]
fn self_update_refuses_missing_or_bad_checksum_and_recovers_pending_swap() {
    let tmp = TempDir::new().expect("tempdir");
    let layout = make_layout(tmp.path());
    let asset_name = release_asset_name().expect("supported arch");
    let v21_bytes = stub_vm_init_script("2.1.0");
    let v21_hash = sha256_hex(&v21_bytes);
    let dl_path = format!("/wagga40/vm-init/releases/download/v2.1.0/{asset_name}");
    let sha_path = format!("{dl_path}.sha256");

    let mode = Arc::new(AtomicUsize::new(0)); // 0=missing, 1=bad_hash, 2=valid
    let mode_srv = mode.clone();
    let v21_srv = v21_bytes.clone();
    let valid_sha = format!("{v21_hash}  {asset_name}\n");
    let server = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        if url == "/wagga40/vm-init/releases/latest" {
            let _ = req.respond(Response::empty(StatusCode(302)).with_header(make_header(
                "Location",
                "/wagga40/vm-init/releases/tag/v2.1.0",
            )));
        } else if url == "/wagga40/vm-init/releases/tag/v2.1.0" {
            let _ = req.respond(Response::from_string("ok"));
        } else if url == dl_path {
            let _ = req.respond(
                Response::from_data(v21_srv.clone())
                    .with_header(make_header("Content-Length", &v21_srv.len().to_string())),
            );
        } else if url == sha_path {
            match mode_srv.load(Ordering::SeqCst) {
                0 => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
                1 => {
                    let bad = format!("{}  {asset_name}\n", "f".repeat(64));
                    let _ = req.respond(Response::from_string(bad));
                }
                _ => {
                    let _ = req.respond(Response::from_string(valid_sha.clone()));
                }
            }
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });

    let managed_bin = layout.prefix.join("bin/vm-init");
    let orig_bytes = stub_vm_init_script("2.0.0");
    write_executable(&managed_bin, &orig_bytes);
    ManagedMeta {
        bin_dir: layout.bin_dir.clone(),
        no_symlink: true,
        forge_url: server.base_url.clone(),
        repo: "wagga40/vm-init".to_string(),
    }
    .write_to(&layout.prefix)
    .expect("write managed meta");

    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());

    // 1. Missing .sha256 sidecar -> refused, original untouched
    mode.store(0, Ordering::SeqCst);
    let err = run_update(
        &layout,
        &client,
        UpdateAction::Apply,
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(matches!(err, Err(UpdateError::ChecksumRequired(_))));
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // 2. Bad .sha256 hash -> refused, original untouched
    mode.store(1, Ordering::SeqCst);
    let err = run_update(
        &layout,
        &client,
        UpdateAction::Apply,
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(matches!(
        err,
        Err(UpdateError::Forge(ForgeError::ChecksumMismatch { .. }))
    ));
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // 3. Pre-existing .bin-pending auto-restores cleanly before updating
    // Simulate a torn swap where managed_bin is broken and .bin-pending holds good 2.0.0
    write_executable(&managed_bin, b"#!/bin/sh\nexit 1\n");
    let pending = layout.prefix.join(".bin-pending");
    write_executable(&pending, &orig_bytes);
    mode.store(0, Ordering::SeqCst); // Even if subsequent download fails, pending must already be restored!
    let err = run_update(
        &layout,
        &client,
        UpdateAction::Apply,
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(err.is_err());
    assert!(!pending.exists(), ".bin-pending must have been recovered");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // Now simulate torn swap again with valid checksum -> recovers AND completes upgrade to 2.1.0
    write_executable(&managed_bin, b"#!/bin/sh\nexit 1\n");
    write_executable(&pending, &orig_bytes);
    mode.store(2, Ordering::SeqCst);
    run_update(
        &layout,
        &client,
        UpdateAction::Apply,
        &managed_bin,
        "2.0.0",
        None,
    )
    .expect("recover pending and apply valid update");
    assert!(!pending.exists());
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.1.0");
    assert_eq!(
        run_stub_version(&layout.prefix.join(".bin-previous")),
        "vm-init 2.0.0"
    );

    // Ensure symlink refusal check also leaves unrelated symlink target intact (sanity check)
    let bad_link_dir = tmp.path().join("bad-prefix");
    fs::create_dir_all(&bad_link_dir).expect("bad prefix");
    let dummy = tmp.path().join("dummy");
    fs::write(&dummy, b"x").expect("dummy");
    symlink(&dummy, bad_link_dir.join(".bin-pending")).expect("symlink pending");
    let bad_layout = Layout::new(bad_link_dir.clone(), tmp.path().join("bin"), true, None);
    let bad_bin = bad_link_dir.join("bin/vm-init");
    write_executable(&bad_bin, &orig_bytes);
    ManagedMeta::default()
        .write_to(&bad_link_dir)
        .expect("meta");
    assert!(matches!(
        run_update(
            &bad_layout,
            &client,
            UpdateAction::Apply,
            &bad_bin,
            "2.0.0",
            Some((&server.base_url, "wagga40/vm-init")),
        ),
        Err(UpdateError::UnmanagedPath(_))
    ));
}

#[test]
fn self_update_upgrades_v1_symlink_and_rolls_back_post_swap_failure() {
    let tmp = TempDir::new().expect("tempdir");
    let layout = make_layout(tmp.path());
    let asset_name = release_asset_name().expect("supported arch");
    let dl_path = format!("/wagga40/vm-init/releases/download/v2.1.0/{asset_name}");
    let sha_path = format!("{dl_path}.sha256");

    // 1. Upgrade from v1 symlink layout (<prefix>/bin/vm-init -> ../app/vm-init.sh)
    let v21_ok = stub_vm_init_script("2.1.0");
    let v21_ok_hash = sha256_hex(&v21_ok);
    let ok_payload = v21_ok.clone();
    let ok_sha = format!("{v21_ok_hash}  {asset_name}\n");
    let server = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        if url == "/wagga40/vm-init/releases/latest" {
            let _ = req.respond(Response::empty(StatusCode(302)).with_header(make_header(
                "Location",
                "/wagga40/vm-init/releases/tag/v2.1.0",
            )));
        } else if url == dl_path {
            let _ = req.respond(
                Response::from_data(ok_payload.clone())
                    .with_header(make_header("Content-Length", &ok_payload.len().to_string())),
            );
        } else if url == sha_path {
            let _ = req.respond(Response::from_string(ok_sha.clone()));
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });

    let app_script = layout.prefix.join("app/vm-init.sh");
    write_executable(&app_script, &stub_vm_init_script("1.12.0"));
    fs::create_dir_all(layout.prefix.join("bin")).expect("bin dir");
    let managed_bin = layout.prefix.join("bin/vm-init");
    symlink("../app/vm-init.sh", &managed_bin).expect("v1 symlink");
    write_executable(&layout.prefix.join("bin/yq"), b"#!/bin/sh\n");
    fs::write(
        layout.prefix.join(MANAGED_META_FILE),
        format!("{}\n0\n", layout.bin_dir.display()),
    )
    .expect("v1 2-line meta");
    fs::create_dir_all(&layout.config_dir).expect("config dir");
    fs::write(layout.config_dir.join("vm-init.yml"), b"users: []\n").expect("config");

    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());
    run_update(
        &layout,
        &client,
        UpdateAction::Apply,
        &managed_bin,
        "1.12.0",
        Some((&server.base_url, "wagga40/vm-init")),
    )
    .expect("v1 -> v2 upgrade should succeed");
    let meta = fs::symlink_metadata(&managed_bin).expect("meta");
    assert!(meta.file_type().is_file(), "v2 binary must be regular file");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.1.0");
    assert!(!layout.prefix.join("app").exists(), "v1 app retired");
    assert!(!layout.prefix.join("bin/yq").exists(), "v1 yq retired");
    assert!(layout.config_dir.join("vm-init.yml").is_file());
    let upgraded_meta = ManagedMeta::read_from(&layout.prefix)
        .expect("read meta")
        .expect("meta exists");
    assert_eq!(upgraded_meta.forge_url, server.base_url);

    // 2. Post-swap validation failure automatically restores previous binary from .bin-pending
    let tmp2 = TempDir::new().expect("tempdir2");
    let layout2 = make_layout(tmp2.path());
    let dl_path2 = format!("/wagga40/vm-init/releases/download/v2.1.0/{asset_name}");
    let sha_path2 = format!("{dl_path2}.sha256");
    let marker = tmp2.path().join("swap-validated-once");
    let flaky_bin = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  if [ -f '{}' ]; then\n    echo 'vm-init 9.9.9'\n    exit 0\n  fi\n  echo 'vm-init 2.1.0'\n  exit 0\nfi\nif [ \"$1\" = \"--help\" ]; then\n  touch '{}'\n  exit 0\nfi\nexit 0\n",
        marker.display(),
        marker.display()
    )
    .into_bytes();
    let flaky_hash = sha256_hex(&flaky_bin);
    let flaky_payload = flaky_bin.clone();
    let flaky_sha = format!("{flaky_hash}  {asset_name}\n");
    let server2 = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        if url == "/wagga40/vm-init/releases/latest" {
            let _ = req.respond(Response::empty(StatusCode(302)).with_header(make_header(
                "Location",
                "/wagga40/vm-init/releases/tag/v2.1.0",
            )));
        } else if url == dl_path2 {
            let _ = req.respond(Response::from_data(flaky_payload.clone()).with_header(
                make_header("Content-Length", &flaky_payload.len().to_string()),
            ));
        } else if url == sha_path2 {
            let _ = req.respond(Response::from_string(flaky_sha.clone()));
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });
    let bin2 = layout2.prefix.join("bin/vm-init");
    write_executable(&bin2, &stub_vm_init_script("2.0.0"));
    ManagedMeta {
        bin_dir: layout2.bin_dir.clone(),
        no_symlink: true,
        forge_url: server2.base_url.clone(),
        repo: "wagga40/vm-init".to_string(),
    }
    .write_to(&layout2.prefix)
    .expect("write meta2");
    let err = run_update(&layout2, &client, UpdateAction::Apply, &bin2, "2.0.0", None);
    assert!(matches!(err, Err(UpdateError::ValidationFailed { .. })));
    assert_eq!(run_stub_version(&bin2), "vm-init 2.0.0");
    assert!(!layout2.prefix.join(".bin-pending").exists());
    assert!(!layout2.prefix.join(".bin-previous").exists());

    // 3. Env guards: VM_INIT_UPDATE_CHECK=0 skips passive notice, VM_INIT_NO_SELF_INSTALL=1 skips install
    {
        let _guard = ENV_MUTEX.lock().expect("env lock");
        std::env::set_var("VM_INIT_UPDATE_CHECK", "0");
        assert!(check_passive_notice(&layout, &client, "1.0.0", None).is_none());
        std::env::remove_var("VM_INIT_UPDATE_CHECK");

        std::env::set_var("VM_INIT_NO_SELF_INSTALL", "1");
        let fresh = make_layout(&tmp2.path().join("no-self"));
        let res = install_self_if_standalone(
            &fresh,
            &bin2,
            &server2.base_url,
            "wagga40/vm-init",
            "2.0.0",
            &Cancellation::new(),
        )
        .expect("no self install");
        assert_eq!(res, InstallOutcome::SkippedByEnv);
        std::env::remove_var("VM_INIT_NO_SELF_INSTALL");
    }
}

#[test]
fn forge_client_pinned_tag_fallback_queries_exact_tag_and_rejects_mismatch() {
    let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let paths_srv = seen_paths.clone();
    let holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let holder_srv = holder.clone();
    let pinned_bytes = b"pinned-v1.5.0-bytes".to_vec();
    let pinned_hash = sha256_hex(&pinned_bytes);
    let pinned_payload = pinned_bytes.clone();
    let pinned_sha = format!("{pinned_hash}  tool\n");

    let server = MockServer::spawn(move |req| {
        let path = req.url().to_string();
        paths_srv.lock().expect("lock").push(path.clone());
        let base = holder_srv.lock().expect("lock").clone();
        match path.as_str() {
            "/org/private/releases/download/v1.5.0/tool"
            | "/org/private/releases/download/v1.5.0/tool.sha256"
            | "/org/private/releases/download/v1.6.0/tool" => {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
            "/api/v1/repos/org/private/releases/latest" => {
                // Must NOT be used for pinned tag fallback
                let body = format!(
                    r#"{{"tag_name":"v2.1.0","assets":[{{"name":"tool","browser_download_url":"{base}/wrong-latest"}}]}}"#
                );
                let _ = req.respond(Response::from_string(body));
            }
            "/api/v1/repos/org/private/releases/tags/v1.5.0" => {
                let body = format!(
                    r#"{{"tag_name":"v1.5.0","assets":[{{"name":"tool","browser_download_url":"{base}/assets/v150-tool"}},{{"name":"tool.sha256","browser_download_url":"{base}/assets/v150-sha"}}]}}"#
                );
                let _ = req.respond(Response::from_string(body));
            }
            "/api/v1/repos/org/private/releases/tags/v1.6.0" => {
                // API returns mismatched tag_name -> client must reject it
                let body = format!(
                    r#"{{"tag_name":"v2.1.0","assets":[{{"name":"tool","browser_download_url":"{base}/wrong-latest"}}]}}"#
                );
                let _ = req.respond(Response::from_string(body));
            }
            "/assets/v150-tool" => {
                let _ = req.respond(Response::from_data(pinned_payload.clone()).with_header(
                    make_header("Content-Length", &pinned_payload.len().to_string()),
                ));
            }
            "/assets/v150-sha" => {
                let _ = req.respond(Response::from_string(pinned_sha.clone()));
            }
            _ => {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });
    *holder.lock().expect("lock") = server.base_url.clone();

    let tmp = TempDir::new().expect("tempdir");
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default())
        .with_tokens(None, Some("fj-secret".to_string()));
    assert_eq!(
        client
            .release_by_tag_api_url("https://github.com", "org/private", "v1.5.0")
            .expect("gh tag url"),
        "https://api.github.com/repos/org/private/releases/tags/v1.5.0"
    );
    assert_eq!(
        client
            .release_by_tag_api_url(&server.base_url, "org/private", "v1.5.0")
            .expect("fj tag url"),
        format!(
            "{}/api/v1/repos/org/private/releases/tags/v1.5.0",
            server.base_url
        )
    );

    let dest = tmp.path().join("staged-tool");
    client
        .download_release_asset(
            &server.base_url,
            "org/private",
            "v1.5.0",
            "tool",
            &dest,
            "tool",
        )
        .expect("pinned fallback download");
    assert_eq!(fs::read(&dest).expect("read"), pinned_bytes);
    client
        .verify_sha256_for_release_asset(
            &dest,
            &server.base_url,
            "org/private",
            "v1.5.0",
            "tool.sha256",
        )
        .expect("pinned fallback sha256");

    let err = client.download_release_asset(
        &server.base_url,
        "org/private",
        "v1.6.0",
        "tool",
        &tmp.path().join("mismatch-tool"),
        "tool",
    );
    assert!(
        matches!(&err, Err(ForgeError::InvalidName(msg)) if msg.contains("release tag mismatch")),
        "expected tag mismatch error, got: {err:?}"
    );

    let paths = seen_paths.lock().expect("lock").clone();
    assert!(
        !paths.iter().any(|p| p.ends_with("/releases/latest")),
        "pinned fallback must not query /releases/latest: {paths:?}"
    );
    assert!(paths
        .iter()
        .any(|p| p == "/api/v1/repos/org/private/releases/tags/v1.5.0"));
}

#[test]
fn forge_client_verifies_multi_arch_checksums_by_release_asset_name() {
    let target_bytes = b"amd64-release-binary".to_vec();
    let target_hash = sha256_hex(&target_bytes);
    let other_hash = "a".repeat(64);
    let multi_sums =
        format!("{other_hash}  vm-init-linux-arm64\n{target_hash} *vm-init-linux-amd64\n");
    let sums_srv = multi_sums.clone();

    let server = MockServer::spawn(move |req| {
        if req.url() == "/org/repo/releases/download/v2.1.0/vm-init-linux-amd64.sha256" {
            let _ = req.respond(Response::from_string(sums_srv.clone()));
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });

    let tmp = TempDir::new().expect("tempdir");
    // Stage under a different local filename ("vm-init") just like self-update does.
    let staged = tmp.path().join("vm-init");
    fs::write(&staged, &target_bytes).expect("write staged");
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());
    let outcome = client
        .verify_sha256_for_release_asset(
            &staged,
            &server.base_url,
            "org/repo",
            "v2.1.0",
            "vm-init-linux-amd64.sha256",
        )
        .expect("should match vm-init-linux-amd64 line, not line 0");
    assert_eq!(
        outcome,
        ChecksumOutcome::Verified {
            expected: target_hash.clone(),
            actual: target_hash,
        }
    );
}

#[test]
fn forge_client_rejects_redirect_without_location_header() {
    let server = MockServer::spawn(move |req| {
        let _ = req.respond(Response::from_string("moved body").with_status_code(StatusCode(302)));
    });
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());
    let tmp = TempDir::new().expect("tempdir");
    let dest = tmp.path().join("never-written");

    assert!(matches!(
        client.download_to_file(&format!("{}/asset", server.base_url), &dest, "asset"),
        Err(ForgeError::Redirect(_))
    ));
    assert!(!dest.exists(), "redirect body must not be written to dest");
    assert!(matches!(
        client.verify_sha256_from_url(&dest, &format!("{}/asset.sha256", server.base_url)),
        Err(ForgeError::Redirect(_))
    ));
    assert!(matches!(
        client.latest_release_api(&server.base_url, "org/repo"),
        Err(ForgeError::Redirect(_))
    ));
    assert!(matches!(
        client.latest_tag_via_redirect(&server.base_url, "org/repo", Duration::from_secs(2)),
        Err(ForgeError::Redirect(_))
    ));
}

#[test]
#[ignore]
fn bare_relative_pending_recovery_helper() {
    let exe = Path::new("vm-init");
    let history = Path::new(".vm-init.rollback");
    fs::create_dir_all(history).expect("history dir");
    fs::write(history.join("managed"), b"").expect("managed");
    write_executable(exe, b"#!/bin/sh\nexit 1\n");
    write_executable(&history.join("pending"), &stub_vm_init_script("2.0.0"));

    let layout = Layout::new(
        std::path::PathBuf::from("/nonexistent/prefix"),
        std::path::PathBuf::from("/nonexistent/bin"),
        true,
        None,
    );
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());
    let err = run_update(
        &layout,
        &client,
        UpdateAction::Rollback,
        exe,
        "2.0.0",
        Some(("http://127.0.0.1:1", "wagga40/vm-init")),
    );
    assert!(
        matches!(err, Err(UpdateError::NoPreviousVersion)),
        "expected recovery to succeed before NoPreviousVersion, got: {err:?}"
    );
    assert!(!history.join("pending").exists());
    assert_eq!(run_stub_version(Path::new("./vm-init")), "vm-init 2.0.0");
}

#[test]
fn update_recover_pending_binary_handles_bare_relative_target() {
    let tmp = TempDir::new().expect("tempdir");
    let test_bin = std::env::current_exe().expect("current test exe");
    let out = std::process::Command::new(test_bin)
        .current_dir(tmp.path())
        .args([
            "--ignored",
            "--exact",
            "bare_relative_pending_recovery_helper",
        ])
        .output()
        .expect("spawn helper");
    assert!(
        out.status.success(),
        "helper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn managed_update_honors_saved_meta_bin_dir_and_no_symlink_and_checks_symlink_before_swap() {
    let tmp = TempDir::new().expect("tempdir");
    let asset_name = release_asset_name().expect("supported arch");
    let v21_bytes = stub_vm_init_script("2.1.0");
    let v21_hash = sha256_hex(&v21_bytes);
    let dl_path = format!("/wagga40/vm-init/releases/download/v2.1.0/{asset_name}");
    let sha_path = format!("{dl_path}.sha256");

    let v21_srv = v21_bytes.clone();
    let sha_srv = format!("{v21_hash}  {asset_name}\n");
    let server = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        if url == "/wagga40/vm-init/releases/latest" {
            let _ = req.respond(Response::empty(StatusCode(302)).with_header(make_header(
                "Location",
                "/wagga40/vm-init/releases/tag/v2.1.0",
            )));
        } else if url == dl_path {
            let _ = req.respond(
                Response::from_data(v21_srv.clone())
                    .with_header(make_header("Content-Length", &v21_srv.len().to_string())),
            );
        } else if url == sha_path {
            let _ = req.respond(Response::from_string(sha_srv.clone()));
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });

    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());

    // 1. Saved ManagedMeta has no_symlink=true and custom_bin, while current Layout has
    // no_symlink=false and env_bin -> update MUST NOT create symlink in env_bin or custom_bin.
    let prefix1 = tmp.path().join("p1");
    let env_bin1 = tmp.path().join("env-bin-1");
    let meta_bin1 = tmp.path().join("meta-bin-1");
    let layout1 = Layout::new(prefix1.clone(), env_bin1.clone(), false, None);
    let bin1 = prefix1.join("bin/vm-init");
    write_executable(&bin1, &stub_vm_init_script("2.0.0"));
    ManagedMeta {
        bin_dir: meta_bin1.clone(),
        no_symlink: true,
        forge_url: server.base_url.clone(),
        repo: "wagga40/vm-init".to_string(),
    }
    .write_to(&prefix1)
    .expect("write meta1");

    run_update(&layout1, &client, UpdateAction::Apply, &bin1, "2.0.0", None)
        .expect("managed update with saved no_symlink=true");
    assert_eq!(run_stub_version(&bin1), "vm-init 2.1.0");
    assert!(!env_bin1.join("vm-init").exists());
    assert!(!meta_bin1.join("vm-init").exists());

    // 2. Saved ManagedMeta has no_symlink=false and custom meta_bin2, while current Layout has
    // env_bin2 -> symlink MUST be created in meta_bin2, NOT env_bin2.
    let prefix2 = tmp.path().join("p2");
    let env_bin2 = tmp.path().join("env-bin-2");
    let meta_bin2 = tmp.path().join("meta-bin-2");
    let layout2 = Layout::new(prefix2.clone(), env_bin2.clone(), true, None);
    let bin2 = prefix2.join("bin/vm-init");
    write_executable(&bin2, &stub_vm_init_script("2.0.0"));
    ManagedMeta {
        bin_dir: meta_bin2.clone(),
        no_symlink: false,
        forge_url: server.base_url.clone(),
        repo: "wagga40/vm-init".to_string(),
    }
    .write_to(&prefix2)
    .expect("write meta2");

    run_update(&layout2, &client, UpdateAction::Apply, &bin2, "2.0.0", None)
        .expect("managed update with saved custom bin_dir");
    assert_eq!(run_stub_version(&bin2), "vm-init 2.1.0");
    assert!(!env_bin2.join("vm-init").exists());
    assert_eq!(
        fs::read_link(meta_bin2.join("vm-init")).expect("symlink in meta_bin2"),
        bin2
    );

    // 3. Unmanaged regular file at meta.bin_dir/vm-init refuses BEFORE swapping the binary.
    let prefix3 = tmp.path().join("p3");
    let meta_bin3 = tmp.path().join("meta-bin-3");
    fs::create_dir_all(&meta_bin3).expect("mkdir meta_bin3");
    fs::write(meta_bin3.join("vm-init"), b"unmanaged-user-script").expect("unmanaged");
    let layout3 = Layout::new(prefix3.clone(), tmp.path().join("env-bin-3"), false, None);
    let bin3 = prefix3.join("bin/vm-init");
    write_executable(&bin3, &stub_vm_init_script("2.0.0"));
    ManagedMeta {
        bin_dir: meta_bin3.clone(),
        no_symlink: false,
        forge_url: server.base_url.clone(),
        repo: "wagga40/vm-init".to_string(),
    }
    .write_to(&prefix3)
    .expect("write meta3");

    let err = run_update(&layout3, &client, UpdateAction::Apply, &bin3, "2.0.0", None);
    assert!(matches!(err, Err(UpdateError::UnmanagedPath(_))));
    assert_eq!(
        run_stub_version(&bin3),
        "vm-init 2.0.0",
        "original binary must remain untouched when symlink preflight fails"
    );
    assert!(!prefix3.join(".bin-previous").exists());
    assert!(!prefix3.join(".bin-pending").exists());

    // 4. Standalone update rejects a symlinked `managed` marker inside .<exe>.rollback.
    let standalone_dir = tmp.path().join("standalone-symlink-marker");
    let standalone_bin = standalone_dir.join("vm-init");
    write_executable(&standalone_bin, &stub_vm_init_script("2.0.0"));
    let rollback_dir = standalone_dir.join(".vm-init.rollback");
    fs::create_dir_all(&rollback_dir).expect("mkdir rollback");
    let external = tmp.path().join("external-marker");
    fs::write(&external, b"").expect("external");
    symlink(&external, rollback_dir.join("managed")).expect("symlink managed marker");
    let sl_err = run_update(
        &layout3,
        &client,
        UpdateAction::Rollback,
        &standalone_bin,
        "2.0.0",
        None,
    );
    assert!(matches!(sl_err, Err(UpdateError::UnmanagedPath(_))));
}

#[test]
fn verify_sha256_public_404_with_stale_or_rate_limited_token_returns_missing() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("tool.tar.gz");
    fs::write(&file, b"public-release-payload").expect("write file");

    // 1. Public 404 on direct .sha256 + stale token (401 from API) -> Ok(Missing)
    let server_401 = MockServer::spawn(move |req| match req.url() {
        "/org/public/releases/download/v1.0.0/tool.tar.gz.sha256" => {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
        "/api/v1/repos/org/public/releases/tags/v1.0.0" => {
            let _ = req.respond(Response::empty(StatusCode(401)));
        }
        _ => {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });
    let client_401 = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default())
        .with_tokens(None, Some("stale-token".to_string()));
    let res_401 = client_401
        .verify_sha256_for_release_asset(
            &file,
            &server_401.base_url,
            "org/public",
            "v1.0.0",
            "tool.tar.gz.sha256",
        )
        .expect("public 404 with stale token should fall back to Missing");
    assert!(matches!(res_401, ChecksumOutcome::Missing { .. }));

    // 2. Public 404 on direct .sha256 + rate-limited API (403 X-RateLimit-Remaining: 0) -> Ok(Missing)
    let server_rl = MockServer::spawn(move |req| match req.url() {
        "/org/public/releases/download/v1.0.0/tool.tar.gz.sha256" => {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
        "/api/v1/repos/org/public/releases/tags/v1.0.0" => {
            let _ = req.respond(
                Response::empty(StatusCode(403))
                    .with_header(make_header("X-RateLimit-Remaining", "0")),
            );
        }
        _ => {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });
    let client_rl = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default())
        .with_tokens(None, Some("rate-limited-token".to_string()));
    let res_rl = client_rl
        .verify_sha256_for_release_asset(
            &file,
            &server_rl.base_url,
            "org/public",
            "v1.0.0",
            "tool.tar.gz.sha256",
        )
        .expect("public 404 with rate-limited token should fall back to Missing");
    assert!(matches!(res_rl, ChecksumOutcome::Missing { .. }));

    // 3. Private repo (direct 401) + stale token (API 401) MUST still propagate the error!
    let server_priv = MockServer::spawn(move |req| match req.url() {
        "/org/private/releases/download/v1.0.0/tool.tar.gz.sha256"
        | "/api/v1/repos/org/private/releases/tags/v1.0.0" => {
            let _ = req.respond(Response::empty(StatusCode(401)));
        }
        _ => {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });
    let client_priv = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default())
        .with_tokens(None, Some("bad-private-token".to_string()));
    let err_priv = client_priv.verify_sha256_for_release_asset(
        &file,
        &server_priv.base_url,
        "org/private",
        "v1.0.0",
        "tool.tar.gz.sha256",
    );
    assert!(matches!(
        err_priv,
        Err(ForgeError::HttpStatus { status: 401, .. })
    ));
}

#[test]
fn self_update_from_file_upgrades_managed_and_standalone_offline_with_optional_sha256() {
    let tmp = TempDir::new().expect("tempdir");
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());

    // 1. Managed install with v1 legacy artifacts + adjacent matching .sha256 sidecar.
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("usr-local-bin");
    let layout = Layout::new(prefix.clone(), bin_dir.clone(), false, None);
    let managed_bin = prefix.join("bin/vm-init");
    write_executable(&managed_bin, &stub_vm_init_script("2.0.0"));
    fs::create_dir_all(prefix.join("app")).expect("v1 app dir");
    fs::create_dir_all(prefix.join(".app-previous")).expect("v1 prev dir");
    fs::write(prefix.join("bin/yq"), b"legacy-yq").expect("v1 yq");
    ManagedMeta {
        bin_dir: bin_dir.clone(),
        no_symlink: false,
        forge_url: "https://github.com".to_string(),
        repo: "wagga40/vm-init".to_string(),
    }
    .write_to(&prefix)
    .expect("write meta");

    let src_dir = tmp.path().join("offline-pkg");
    let src_v21 = src_dir.join("vm-init-linux-amd64");
    let v21_bytes = stub_vm_init_script("2.1.0");
    write_executable(&src_v21, &v21_bytes);
    let v21_sha = format!("{}  vm-init-linux-amd64\n", sha256_hex(&v21_bytes));
    fs::write(src_dir.join("vm-init-linux-amd64.sha256"), v21_sha).expect("write sha256");

    run_update(
        &layout,
        &client,
        UpdateAction::FromFile(src_v21.clone()),
        &managed_bin,
        "2.0.0",
        None,
    )
    .expect("offline managed update with matching .sha256 must succeed");

    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.1.0");
    assert_eq!(
        run_stub_version(&prefix.join(".bin-previous")),
        "vm-init 2.0.0"
    );
    assert_eq!(
        fs::read_link(bin_dir.join("vm-init")).expect("symlink"),
        managed_bin
    );
    assert!(!prefix.join("app").exists(), "v1 app/ should be retired");
    assert!(!prefix.join(".app-previous").exists());
    assert!(!prefix.join("bin/yq").exists());

    // Rollback restores 2.0.0 offline.
    run_update(
        &layout,
        &client,
        UpdateAction::Rollback,
        &managed_bin,
        "2.1.0",
        None,
    )
    .expect("offline rollback must restore 2.0.0");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // 2. Managed install WITHOUT adjacent .sha256 (e.g. local cargo build --release, same version).
    let local_build = tmp.path().join("target-release/vm-init");
    write_executable(&local_build, &stub_vm_init_script("2.0.0"));
    run_update(
        &layout,
        &client,
        UpdateAction::FromFile(local_build),
        &managed_bin,
        "2.0.0",
        None,
    )
    .expect("offline update without .sha256 sidecar must succeed even for same version");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // 3. Mismatched adjacent .sha256 MUST fail and preserve current binary.
    let bad_sha_bin = tmp.path().join("bad-sha/vm-init-linux-amd64");
    write_executable(&bad_sha_bin, &stub_vm_init_script("2.2.0"));
    fs::write(
        tmp.path().join("bad-sha/vm-init-linux-amd64.sha256"),
        format!("{}  vm-init-linux-amd64\n", "0".repeat(64)),
    )
    .expect("write bad sha");
    let bad_sha_err = run_update(
        &layout,
        &client,
        UpdateAction::FromFile(bad_sha_bin),
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(
        matches!(
            bad_sha_err,
            Err(UpdateError::Forge(ForgeError::ChecksumMismatch { .. }))
        ),
        "expected ChecksumMismatch, got {bad_sha_err:?}"
    );
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // 4. Missing file, directory, and broken binary fail cleanly without altering target.
    let missing_err = run_update(
        &layout,
        &client,
        UpdateAction::FromFile(tmp.path().join("does-not-exist")),
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(missing_err.is_err());

    let dir_err = run_update(
        &layout,
        &client,
        UpdateAction::FromFile(src_dir.clone()),
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(matches!(dir_err, Err(UpdateError::UnmanagedPath(_))));

    let broken_bin = tmp.path().join("broken/vm-init");
    write_executable(&broken_bin, b"#!/bin/sh\necho broken\nexit 1\n");
    let broken_err = run_update(
        &layout,
        &client,
        UpdateAction::FromFile(broken_bin),
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(matches!(
        broken_err,
        Err(UpdateError::ValidationFailed { .. })
    ));
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // 5. Standalone binary offline update + rollback.
    let standalone_dir = tmp.path().join("standalone-offline");
    let standalone_bin = standalone_dir.join("vm-init");
    write_executable(&standalone_bin, &stub_vm_init_script("2.0.0"));
    run_update(
        &layout,
        &client,
        UpdateAction::FromFile(src_v21),
        &standalone_bin,
        "2.0.0",
        None,
    )
    .expect("offline standalone update must succeed");
    assert_eq!(run_stub_version(&standalone_bin), "vm-init 2.1.0");
    run_update(
        &layout,
        &client,
        UpdateAction::Rollback,
        &standalone_bin,
        "2.1.0",
        None,
    )
    .expect("offline standalone rollback must succeed");
    assert_eq!(run_stub_version(&standalone_bin), "vm-init 2.0.0");
}

fn create_mini_vm_init_repo(dir: &Path, version: &str) {
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"vm-init\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
    )
    .expect("write Cargo.toml");
    fs::write(
        dir.join("Cargo.lock"),
        format!(
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 3\n\n[[package]]\nname = \"vm-init\"\nversion = \"{version}\"\n"
        ),
    )
    .expect("write Cargo.lock");
    fs::write(
        dir.join("src/main.rs"),
        format!(
            "fn main() {{\n    match std::env::args().nth(1).as_deref() {{\n        Some(\"--version\") => println!(\"vm-init {version}\"),\n        Some(\"--help\") => println!(\"Usage: vm-init\"),\n        _ => {{}}\n    }}\n}}\n"
        ),
    )
    .expect("write src/main.rs");
}

#[test]
fn self_update_from_repo_builds_validates_swaps_and_rolls_back_offline() {
    let tmp = TempDir::new().expect("tempdir");
    let client = ForgeClient::new(fast_env(), Cancellation::new(), Redactor::default());

    // 1. Managed install upgraded from a local mini Rust repo (real cargo build --release --locked).
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("usr-local-bin");
    let layout = Layout::new(prefix.clone(), bin_dir.clone(), false, None);
    let managed_bin = prefix.join("bin/vm-init");
    write_executable(&managed_bin, &stub_vm_init_script("2.0.0"));
    fs::create_dir_all(prefix.join("app")).expect("v1 app");
    fs::write(prefix.join("bin/yq"), b"legacy-yq").expect("v1 yq");
    ManagedMeta {
        bin_dir: bin_dir.clone(),
        no_symlink: false,
        forge_url: "https://github.com".to_string(),
        repo: "wagga40/vm-init".to_string(),
    }
    .write_to(&prefix)
    .expect("write meta");

    let repo_dir = tmp.path().join("mini-repo");
    create_mini_vm_init_repo(&repo_dir, "2.3.0");

    run_update(
        &layout,
        &client,
        UpdateAction::FromRepo(repo_dir.clone()),
        &managed_bin,
        "2.0.0",
        None,
    )
    .expect("update --from-repo must build and install 2.3.0");

    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.3.0");
    assert_eq!(
        run_stub_version(&prefix.join(".bin-previous")),
        "vm-init 2.0.0"
    );
    assert_eq!(
        fs::read_link(bin_dir.join("vm-init")).expect("symlink"),
        managed_bin
    );
    assert!(!prefix.join("app").exists(), "v1 app/ should be retired");
    assert!(
        !prefix.join("bin/yq").exists(),
        "v1 bin/yq should be retired"
    );

    // Offline rollback restores 2.0.0.
    run_update(
        &layout,
        &client,
        UpdateAction::Rollback,
        &managed_bin,
        "2.3.0",
        None,
    )
    .expect("rollback must restore 2.0.0");
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // 2. Non-repo directory and wrong-package Cargo.toml are rejected cleanly.
    let not_a_repo = tmp.path().join("empty-dir");
    fs::create_dir_all(&not_a_repo).expect("mkdir empty");
    let empty_err = run_update(
        &layout,
        &client,
        UpdateAction::FromRepo(not_a_repo),
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(matches!(empty_err, Err(UpdateError::BuildFailed { .. })));

    let other_crate = tmp.path().join("other-crate");
    fs::create_dir_all(&other_crate).expect("mkdir other");
    fs::write(
        other_crate.join("Cargo.toml"),
        "[package]\nname = \"something-else\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    )
    .expect("write other Cargo.toml");
    let other_err = run_update(
        &layout,
        &client,
        UpdateAction::FromRepo(other_crate),
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(matches!(other_err, Err(UpdateError::BuildFailed { .. })));

    // 3. Compile error fails cleanly and leaves installed binary untouched.
    let broken_repo = tmp.path().join("broken-repo");
    create_mini_vm_init_repo(&broken_repo, "2.4.0");
    fs::write(
        broken_repo.join("src/main.rs"),
        "fn main() { syntax error !!! }\n",
    )
    .expect("break main.rs");
    let compile_err = run_update(
        &layout,
        &client,
        UpdateAction::FromRepo(broken_repo),
        &managed_bin,
        "2.0.0",
        None,
    );
    assert!(matches!(compile_err, Err(UpdateError::BuildFailed { .. })));
    assert_eq!(run_stub_version(&managed_bin), "vm-init 2.0.0");

    // 4. Standalone binary also upgrades from local repo cleanly.
    let standalone_dir = tmp.path().join("standalone-from-repo");
    let standalone_bin = standalone_dir.join("vm-init");
    write_executable(&standalone_bin, &stub_vm_init_script("2.0.0"));
    run_update(
        &layout,
        &client,
        UpdateAction::FromRepo(repo_dir),
        &standalone_bin,
        "2.0.0",
        None,
    )
    .expect("standalone update --from-repo must succeed");
    assert_eq!(run_stub_version(&standalone_bin), "vm-init 2.3.0");
}
