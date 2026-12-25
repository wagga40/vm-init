use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use sha2::{Digest, Sha256};
use tempfile::tempdir;
use tiny_http::{Header, Response, Server, StatusCode};
use vm_init::layout::{ManagedMeta, MANAGED_META_FILE};

fn script_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/install.sh")
}

fn run_bash(args: &[&str]) -> std::process::Output {
    Command::new("bash")
        .args(args)
        .output()
        .expect("bash must execute")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn spawn_mock_forgejo(
    payload: Vec<u8>,
    sha_sidecar: String,
    corrupt_payload: Vec<u8>,
) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let server = Server::http("127.0.0.1:0").expect("bind mock Forgejo server");
    let addr = server.server_addr().to_ip().expect("tcp socket addr");
    let base_url = format!("http://{addr}");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let base_for_thread = base_url.clone();

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            let Ok(Some(req)) = server.recv_timeout(std::time::Duration::from_millis(50)) else {
                continue;
            };
            let path = req.url().to_string();
            match path.as_str() {
                "/owner/repo/releases/latest" => {
                    let loc = Header::from_bytes(
                        &b"Location"[..],
                        format!("{base_for_thread}/owner/repo/releases/tag/v2.0.0").as_bytes(),
                    )
                    .unwrap();
                    let resp = Response::empty(StatusCode(302)).with_header(loc);
                    let _ = req.respond(resp);
                }
                "/owner/repo/releases/tag/v2.0.0" => {
                    let _ =
                        req.respond(Response::from_string("release page").with_status_code(200));
                }
                "/private/repo/releases/latest" => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
                "/api/v1/repos/private/repo/releases/latest" => {
                    let authed = req.headers().iter().any(|h| {
                        h.field.equiv("Authorization") && h.value.as_str() == "token secret-fj-tok"
                    });
                    if authed {
                        let body = r#"{"tag_name":"v2.1.0","assets":[{"name":"vm-init-linux-amd64","browser_download_url":"http://example.invalid/bin"}]}"#;
                        let ct = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                            .unwrap();
                        let _ = req.respond(
                            Response::from_string(body)
                                .with_status_code(200)
                                .with_header(ct),
                        );
                    } else {
                        let _ = req.respond(Response::empty(StatusCode(401)));
                    }
                }
                "/owner/repo/releases/download/v2.0.0/vm-init-linux-amd64" => {
                    let resp = Response::new(
                        StatusCode(200),
                        vec![],
                        Cursor::new(payload.clone()),
                        Some(payload.len()),
                        None,
                    );
                    let _ = req.respond(resp);
                }
                "/owner/repo/releases/download/v2.0.0/vm-init-linux-amd64.sha256" => {
                    let _ = req
                        .respond(Response::from_string(sha_sidecar.clone()).with_status_code(200));
                }
                "/bad/repo/releases/download/v2.0.0/vm-init-linux-amd64" => {
                    let resp = Response::new(
                        StatusCode(200),
                        vec![],
                        Cursor::new(corrupt_payload.clone()),
                        Some(corrupt_payload.len()),
                        None,
                    );
                    let _ = req.respond(resp);
                }
                "/bad/repo/releases/download/v2.0.0/vm-init-linux-amd64.sha256" => {
                    let unrelated = format!("{}  some-other-file\n", sha256_hex(&corrupt_payload));
                    let _ = req.respond(Response::from_string(unrelated).with_status_code(200));
                }
                _ => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
            }
        }
    });

    (base_url, stop, handle)
}

fn source_and_run(script: &Path, snippet: &str, envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new("bash");
    cmd.arg("-euo")
        .arg("pipefail")
        .arg("-c")
        .arg(format!("source \"$VM_INIT_TEST_SCRIPT\"\n{snippet}"))
        .env("VM_INIT_TEST_SCRIPT", script);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("sourced bash snippet must execute")
}

#[test]
fn install_sh_help_flags_and_missing_value_errors() {
    let script = script_path();
    let script_str = script.to_str().unwrap();

    for flag in ["--help", "-h"] {
        let out = run_bash(&[script_str, flag]);
        assert!(
            out.status.success(),
            "{flag} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        for expected in [
            "--forge-url",
            "--repo",
            "--version",
            "--from-file",
            "--from-repo",
            "--prefix",
            "--no-symlink",
            "--help, -h",
            "VM_INIT_FORGE_URL",
            "VM_INIT_REPO",
            "VM_INIT_VERSION",
            "VM_INIT_FROM_FILE",
            "VM_INIT_FROM_REPO",
            "VM_INIT_PREFIX",
            "VM_INIT_BIN_DIR",
            "VM_INIT_NO_SYMLINK",
        ] {
            assert!(
                stdout.contains(expected),
                "{flag} output missing '{expected}':\n{stdout}"
            );
        }
    }

    // Unknown option exits 1
    let unknown = run_bash(&[script_str, "--unknown-flag"]);
    assert_eq!(unknown.status.code(), Some(1));

    // Missing values (EOF or next flag) exit 1
    for opt in [
        "--forge-url",
        "--repo",
        "--version",
        "--from-file",
        "--from-repo",
        "--prefix",
    ] {
        let eof = run_bash(&[script_str, opt]);
        assert_eq!(eof.status.code(), Some(1), "expected exit 1 for bare {opt}");
        let dashed = run_bash(&[script_str, opt, "--no-symlink"]);
        assert_eq!(
            dashed.status.code(),
            Some(1),
            "expected exit 1 for {opt} --no-symlink"
        );
    }

    // Mutually exclusive source options exit 1
    for bad in [
        &["--from-file", "/tmp/bin", "--version", "v2.0.0"][..],
        &["--from-repo", ".", "--version", "v2.0.0"][..],
        &["--from-file", "/tmp/bin", "--from-repo", "."][..],
    ] {
        let mut args = vec![script_str];
        args.extend_from_slice(bad);
        let conflict = run_bash(&args);
        assert_eq!(
            conflict.status.code(),
            Some(1),
            "expected exit 1 for conflicting options {bad:?}"
        );
    }

    // Invalid forge URL rejected
    for bad_url in [
        "ftp://example.com",
        "https://",
        "https://git.example.com?x=1",
        "https://git.example.com#frag",
    ] {
        let res = run_bash(&[script_str, "--forge-url", bad_url]);
        assert_eq!(
            res.status.code(),
            Some(1),
            "expected exit 1 for invalid --forge-url {bad_url}"
        );
    }

    // Bounded curl timeouts and binary asset naming present in script
    let content = fs::read_to_string(&script).expect("read install.sh");
    assert!(content.contains("--connect-timeout"));
    assert!(content.contains("--max-time"));
    assert!(content.contains("vm-init-linux-"));
    assert!(!content.contains("vm-init.tar.gz"));
    assert!(!content.contains("modules/_layout.sh"));
}

#[test]
fn install_sh_passes_bash_n_and_downloads_from_mock_forgejo_url() {
    let script = script_path();
    let script_str = script.to_str().unwrap();

    let syntax = run_bash(&["-n", script_str]);
    assert!(
        syntax.status.success(),
        "bash -n failed: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    // Pure URL, repo, and arch helpers
    let helpers = source_and_run(
        &script,
        r#"
test "$(normalize_forge_url 'https://github.com///')" = 'https://github.com'
test "$(normalize_forge_url 'https://codeberg.org/')" = 'https://codeberg.org'
! normalize_forge_url 'ftp://example.com' >/dev/null 2>&1
! normalize_forge_url 'https://git.example.com?foo=bar' >/dev/null 2>&1
test "$(validate_repo 'wagga40/vm-init')" = 'wagga40/vm-init'
! validate_repo '../evil' >/dev/null 2>&1
! validate_repo 'noslash' >/dev/null 2>&1
test "$(detect_arch x86_64)" = 'amd64'
test "$(detect_arch aarch64)" = 'arm64'
test "$(detect_arch arm64)" = 'arm64'
! detect_arch i686 >/dev/null 2>&1
echo "$(asset_download_url 'https://github.com/' 'wagga40/vm-init' 'v2.0.0' 'vm-init-linux-amd64')"
echo "$(asset_download_url 'https://codeberg.org///' 'alice/vm-init' 'v2.0.0' 'vm-init-linux-arm64')"
"#,
        &[],
    );
    assert!(
        helpers.status.success(),
        "helper assertions failed: stdout={} stderr={}",
        String::from_utf8_lossy(&helpers.stdout),
        String::from_utf8_lossy(&helpers.stderr)
    );
    let helper_lines: Vec<&str> = std::str::from_utf8(&helpers.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(
        helper_lines,
        vec![
            "https://github.com/wagga40/vm-init/releases/download/v2.0.0/vm-init-linux-amd64",
            "https://codeberg.org/alice/vm-init/releases/download/v2.0.0/vm-init-linux-arm64",
        ]
    );

    // Live mock Forgejo redirect, private API token fallback, multi-line checksum download,
    // unrelated-checksum rejection, and ManagedMeta round-trip.
    let payload = b"#!/bin/sh\necho fake-vm-init\n".to_vec();
    let corrupt_payload = b"corrupt-binary".to_vec();
    let amd64_sha = sha256_hex(&payload);
    let arm64_sha = sha256_hex(b"other-arch-bytes");
    let sha_sidecar =
        format!("{arm64_sha}  vm-init-linux-arm64\n{amd64_sha}  *vm-init-linux-amd64\n");

    let (base_url, stop, handle) =
        spawn_mock_forgejo(payload.clone(), sha_sidecar, corrupt_payload);
    let tmp = tempdir().unwrap();
    let dst = tmp.path().join("vm-init-linux-amd64");
    let bad_dst = tmp.path().join("bad-bin");
    let prefix = tmp.path().join("opt-vm-init");
    fs::create_dir_all(&prefix).unwrap();

    let snippet = format!(
        r#"
tag=$(resolve_latest_tag "{base_url}" "owner/repo")
test "$tag" = "v2.0.0"

priv_tag=$(FORGEJO_TOKEN="secret-fj-tok" resolve_latest_tag "{base_url}" "private/repo")
test "$priv_tag" = "v2.1.0"

download_and_verify_asset "{base_url}" "owner/repo" "v2.0.0" "vm-init-linux-amd64" "{dst}"
cmp -s "{dst}" <(printf '%s' '#!/bin/sh
echo fake-vm-init
')

if download_and_verify_asset "{base_url}" "bad/repo" "v2.0.0" "vm-init-linux-amd64" "{bad_dst}" >/dev/null 2>&1; then
  echo "expected unrelated checksum to fail" >&2
  exit 1
fi

VM_INIT_PREFIX="{prefix}"
VM_INIT_BIN_DIR="/custom/bin"
VM_INIT_NO_SYMLINK="1"
VM_INIT_FORGE_URL="{base_url}"
VM_INIT_REPO="owner/repo"
write_managed_meta
"#,
        dst = dst.display(),
        bad_dst = bad_dst.display(),
        prefix = prefix.display(),
    );

    let live = source_and_run(&script, &snippet, &[]);
    stop.store(true, Ordering::Release);
    handle.join().unwrap();

    assert!(
        live.status.success(),
        "mock Forgejo flow failed: stdout={} stderr={}",
        String::from_utf8_lossy(&live.stdout),
        String::from_utf8_lossy(&live.stderr)
    );

    let raw_meta = fs::read_to_string(prefix.join(MANAGED_META_FILE)).unwrap();
    let parsed =
        ManagedMeta::parse(&raw_meta).expect("ManagedMeta::parse must accept install.sh output");
    assert_eq!(parsed.bin_dir, PathBuf::from("/custom/bin"));
    assert!(parsed.no_symlink);
    assert_eq!(parsed.forge_url, base_url);
    assert_eq!(parsed.repo, "owner/repo");
}

#[test]
fn install_sh_extracts_github_asset_url_ignoring_uploader_and_release_urls() {
    let script = script_path();
    let payload = b"private-github-binary-bytes".to_vec();

    // Realistic GitHub API release JSON on a single line so the first asset shares
    // the line with release-level "url" and "author.url", plus nested "uploader.url"
    // appearing after the asset's own "url" and a decoy "assets" snippet inside "body".
    let server = Server::http("127.0.0.1:0").expect("bind mock GitHub API server");
    let addr = server.server_addr().to_ip().expect("tcp socket addr");
    let base_url = format!("http://{addr}");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let release_json = format!(
        r#"{{"url":"{base_url}/repos/owner/repo/releases/1","author":{{"login":"relbot","url":"{base_url}/users/relbot"}},"body":"decoy \"assets\":[{{\"name\":\"vm-init-linux-amd64\",\"url\":\"{base_url}/evil\"}}]","tag_name":"v2.0.0","assets":[{{"url":"{base_url}/repos/owner/repo/releases/assets/101","id":101,"name":"vm-init-linux-amd64","uploader":{{"login":"bot","id":7,"url":"{base_url}/users/bot"}},"browser_download_url":"{base_url}/owner/repo/releases/download/v2.0.0/vm-init-linux-amd64"}},{{"url":"{base_url}/repos/owner/repo/releases/assets/102","id":102,"name":"vm-init-linux-arm64","uploader":{{"login":"bot","id":7,"url":"{base_url}/users/bot"}},"browser_download_url":"{base_url}/owner/repo/releases/download/v2.0.0/vm-init-linux-arm64"}}]}}"#
    );
    let release_json_for_thread = release_json.clone();
    let payload_for_thread = payload.clone();

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            let Ok(Some(req)) = server.recv_timeout(std::time::Duration::from_millis(50)) else {
                continue;
            };
            let path = req.url().to_string();
            let has_bearer = req.headers().iter().any(|h| {
                h.field.equiv("Authorization") && h.value.as_str() == "Bearer gh-secret-tok"
            });
            match path.as_str() {
                "/owner/repo/releases/download/v2.0.0/vm-init-linux-amd64" => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
                "/repos/owner/repo/releases/tags/v2.0.0" if has_bearer => {
                    let ct =
                        Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
                    let _ = req.respond(
                        Response::from_string(release_json_for_thread.clone())
                            .with_status_code(200)
                            .with_header(ct),
                    );
                }
                "/repos/owner/repo/releases/assets/101" => {
                    let wants_octet = req.headers().iter().any(|h| {
                        h.field.equiv("Accept") && h.value.as_str() == "application/octet-stream"
                    });
                    if has_bearer && wants_octet {
                        let resp = Response::new(
                            StatusCode(200),
                            vec![],
                            Cursor::new(payload_for_thread.clone()),
                            Some(payload_for_thread.len()),
                            None,
                        );
                        let _ = req.respond(resp);
                    } else {
                        let _ = req.respond(Response::empty(StatusCode(401)));
                    }
                }
                "/users/bot" | "/users/relbot" | "/repos/owner/repo/releases/1" | "/evil" => {
                    let _ = req.respond(Response::empty(StatusCode(500)));
                }
                _ => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
            }
        }
    });

    let tmp = tempdir().unwrap();
    let dest = tmp.path().join("private-bin");
    let json_file = tmp.path().join("release.json");
    fs::write(&json_file, &release_json).unwrap();

    let snippet = format!(
        r#"
json="$(cat "{json_file}")"
test "$(extract_api_asset_url "$json" "vm-init-linux-amd64" 1)" = "{base_url}/repos/owner/repo/releases/assets/101"
test "$(extract_api_asset_url "$json" "vm-init-linux-arm64" 1)" = "{base_url}/repos/owner/repo/releases/assets/102"
test "$(extract_api_asset_url "$json" "vm-init-linux-amd64" 0)" = "{base_url}/owner/repo/releases/download/v2.0.0/vm-init-linux-amd64"
test -z "$(extract_api_asset_url "$json" "missing-asset" 1)"

test "$(_extract_api_asset_url_awk "$json" "vm-init-linux-amd64" "url")" = "{base_url}/repos/owner/repo/releases/assets/101"
test "$(_extract_api_asset_url_awk "$json" "vm-init-linux-arm64" "url")" = "{base_url}/repos/owner/repo/releases/assets/102"
test "$(_extract_api_asset_url_awk "$json" "vm-init-linux-amd64" "browser_download_url")" = "{base_url}/owner/repo/releases/download/v2.0.0/vm-init-linux-amd64"
test -z "$(_extract_api_asset_url_awk "$json" "missing-asset" "url")"

# Exercise download_release_file() private GitHub API fallback end-to-end.
is_github_forge() {{ return 0; }}
release_api_tag_url() {{ printf '%s/repos/%s/releases/tags/%s\n' "{base_url}" "$2" "$3"; }}
GH_TOKEN="gh-secret-tok" download_release_file "{base_url}" "owner/repo" "v2.0.0" "vm-init-linux-amd64" "{dest}"
"#,
        json_file = json_file.display(),
        dest = dest.display(),
    );

    let out = source_and_run(&script, &snippet, &[]);
    stop.store(true, Ordering::Release);
    handle.join().unwrap();

    assert!(
        out.status.success(),
        "private GitHub API fallback failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(&dest).unwrap(), payload);
}

#[test]
fn install_sh_stages_on_target_fs_and_rolls_back_atomically_on_symlink_failure() {
    let script = script_path();
    let content = fs::read_to_string(&script).expect("read install.sh");
    assert!(content.contains(r#"mktemp "${bin_root}/.vm-init.stage.XXXXXX""#));
    assert!(content.contains(r#"mktemp "${bin_root}/.vm-init.rollback.XXXXXX""#));
    assert!(content.contains("chown 0:0"));
    assert!(!content.contains(r#"mv -f "$staged" "$target""#));
    assert!(!content.contains(r#"cp -p "$previous" "$target""#));

    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("opt-vm-init");
    let stage_dir = tmp.path().join("other-fs-stage");
    let bad_bin_dir = tmp.path().join("bin-dir-is-a-file");
    let ok_bin_dir = tmp.path().join("usr-local-bin");
    fs::create_dir_all(&stage_dir).unwrap();
    fs::write(&bad_bin_dir, "blocking-file").unwrap();

    let v1 = stage_dir.join("vm-init-1.0.0");
    let v2 = stage_dir.join("vm-init-2.0.0");
    fs::write(
        &v1,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 1.0.0'; fi\nexit 0\n",
    )
    .unwrap();
    fs::write(
        &v2,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.0.0'; fi\nexit 0\n",
    )
    .unwrap();

    // 1. Fresh install of v1.0.0 with symlink failure cleans up target and staging files.
    let fresh_fail = source_and_run(
        &script,
        &format!(
            r#"
VM_INIT_PREFIX="{prefix}"
VM_INIT_BIN_DIR="{bad_bin_dir}"
VM_INIT_NO_SYMLINK="0"
VM_INIT_FORGE_URL="https://github.com"
VM_INIT_REPO="wagga40/vm-init"
if install_binary_atomically "{v1}" "1.0.0" >/dev/null 2>&1; then
  echo "expected symlink failure on fresh install" >&2
  exit 1
fi
"#,
            prefix = prefix.display(),
            bad_bin_dir = bad_bin_dir.display(),
            v1 = v1.display(),
        ),
        &[],
    );
    assert!(
        fresh_fail.status.success(),
        "fresh symlink-failure check failed: stderr={}",
        String::from_utf8_lossy(&fresh_fail.stderr)
    );
    assert!(!prefix.join("bin/vm-init").exists());

    // 2. Successful install of v1.0.0, then failing upgrade to v2.0.0 atomically restores v1.0.0.
    let upgrade_rollback = source_and_run(
        &script,
        &format!(
            r#"
VM_INIT_PREFIX="{prefix}"
VM_INIT_BIN_DIR="{ok_bin_dir}"
VM_INIT_NO_SYMLINK="0"
VM_INIT_FORGE_URL="https://github.com"
VM_INIT_REPO="wagga40/vm-init"
install_binary_atomically "{v1}" "1.0.0"
test "$("{prefix}/bin/vm-init" --version)" = "vm-init 1.0.0"
test -L "{ok_bin_dir}/vm-init"

VM_INIT_BIN_DIR="{bad_bin_dir}"
if install_binary_atomically "{v2}" "2.0.0" >/dev/null 2>&1; then
  echo "expected symlink failure on upgrade" >&2
  exit 1
fi
test "$("{prefix}/bin/vm-init" --version)" = "vm-init 1.0.0"
test -f "{prefix}/.bin-previous"
"#,
            prefix = prefix.display(),
            ok_bin_dir = ok_bin_dir.display(),
            bad_bin_dir = bad_bin_dir.display(),
            v1 = v1.display(),
            v2 = v2.display(),
        ),
        &[],
    );
    assert!(
        upgrade_rollback.status.success(),
        "upgrade rollback check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&upgrade_rollback.stdout),
        String::from_utf8_lossy(&upgrade_rollback.stderr)
    );

    // Ensure no leftover staging or rollback temp files remain in <prefix>/bin/.
    let entries: Vec<String> = fs::read_dir(prefix.join("bin"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["vm-init".to_string()]);
}

#[test]
fn install_sh_from_file_installs_offline_verifies_optional_sha256_and_retires_v1() {
    let script = script_path();
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("usr-local-bin");
    let src_dir = tmp.path().join("offline");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(prefix.join("app")).unwrap();
    fs::create_dir_all(prefix.join(".app-previous")).unwrap();
    fs::create_dir_all(prefix.join("bin")).unwrap();
    fs::write(prefix.join("bin/yq"), b"legacy-yq").unwrap();

    let v20 = src_dir.join("vm-init-v20");
    let v20_bytes =
        b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.0.0'; fi\nexit 0\n";
    fs::write(&v20, v20_bytes).unwrap();

    let v21 = src_dir.join("vm-init-linux-amd64");
    let v21_bytes =
        b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.1.0'; fi\nexit 0\n";
    fs::write(&v21, v21_bytes).unwrap();
    let v21_sha = format!("{}  vm-init-linux-amd64\n", sha256_hex(v21_bytes));
    fs::write(src_dir.join("vm-init-linux-amd64.sha256"), v21_sha).unwrap();

    let bad_sha_bin = src_dir.join("vm-init-bad");
    fs::write(&bad_sha_bin, v21_bytes).unwrap();
    fs::write(
        src_dir.join("vm-init-bad.sha256"),
        format!("{}  vm-init-bad\n", "0".repeat(64)),
    )
    .unwrap();

    let broken = src_dir.join("vm-init-broken");
    fs::write(&broken, b"#!/bin/sh\necho nope\nexit 1\n").unwrap();

    let snippet = format!(
        r#"
VM_INIT_PREFIX="{prefix}"
VM_INIT_BIN_DIR="{bin_dir}"
VM_INIT_NO_SYMLINK="0"
VM_INIT_FORGE_URL="https://github.com"
VM_INIT_REPO="wagga40/vm-init"

# 1. Stage local binary WITHOUT adjacent .sha256 (e.g. target/release/vm-init)
tmp1="$(mktemp -d)"
stage_local_binary "{v20}" "$tmp1/staged"
ver1="$(probe_binary_version "$tmp1/staged")"
test "$ver1" = "2.0.0"
validate_binary "$tmp1/staged" "$ver1"
install_binary_atomically "$tmp1/staged" "$ver1"
test "$("{prefix}/bin/vm-init" --version)" = "vm-init 2.0.0"
test ! -e "{prefix}/app"
test ! -e "{prefix}/.app-previous"
test ! -e "{prefix}/bin/yq"
rm -rf "$tmp1"

# 2. Upgrade from local binary WITH matching adjacent .sha256
tmp2="$(mktemp -d)"
stage_local_binary "{v21}" "$tmp2/staged"
ver2="$(probe_binary_version "$tmp2/staged")"
test "$ver2" = "2.1.0"
validate_binary "$tmp2/staged" "$ver2"
install_binary_atomically "$tmp2/staged" "$ver2"
test "$("{prefix}/bin/vm-init" --version)" = "vm-init 2.1.0"
test "$("{prefix}/.bin-previous" --version)" = "vm-init 2.0.0"
test -L "{bin_dir}/vm-init"
rm -rf "$tmp2"

# 3. Mismatched adjacent .sha256 must fail
tmp3="$(mktemp -d)"
if stage_local_binary "{bad_sha}" "$tmp3/staged" >/dev/null 2>&1; then
  echo "expected mismatched sha256 to fail" >&2
  exit 1
fi
rm -rf "$tmp3"

# 4. Missing file and directory must fail
tmp4="$(mktemp -d)"
if stage_local_binary "{src_dir}/missing" "$tmp4/staged" >/dev/null 2>&1; then
  echo "expected missing file to fail" >&2
  exit 1
fi
if stage_local_binary "{src_dir}" "$tmp4/staged" >/dev/null 2>&1; then
  echo "expected directory to fail" >&2
  exit 1
fi
rm -rf "$tmp4"

# 5. Broken binary fails probe_binary_version
tmp5="$(mktemp -d)"
stage_local_binary "{broken}" "$tmp5/staged"
if probe_binary_version "$tmp5/staged" >/dev/null 2>&1; then
  echo "expected broken binary to fail version probe" >&2
  exit 1
fi
rm -rf "$tmp5"
"#,
        prefix = prefix.display(),
        bin_dir = bin_dir.display(),
        src_dir = src_dir.display(),
        v20 = v20.display(),
        v21 = v21.display(),
        bad_sha = bad_sha_bin.display(),
        broken = broken.display(),
    );

    let out = source_and_run(&script, &snippet, &[]);
    assert!(
        out.status.success(),
        "offline install.sh checks failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn install_sh_from_repo_builds_validates_and_installs_atomically() {
    let script = script_path();
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("usr-local-bin");
    let repo_dir = tmp.path().join("mini-repo");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::write(
        repo_dir.join("Cargo.toml"),
        "[package]\nname = \"vm-init\"\nversion = \"2.3.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo_dir.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"vm-init\"\nversion = \"2.3.0\"\n",
    )
    .unwrap();
    fs::write(
        repo_dir.join("src/main.rs"),
        "fn main() {\n    match std::env::args().nth(1).as_deref() {\n        Some(\"--version\") => println!(\"vm-init 2.3.0\"),\n        Some(\"--help\") => println!(\"Usage: vm-init\"),\n        _ => {}\n    }\n}\n",
    )
    .unwrap();

    let not_repo = tmp.path().join("empty");
    fs::create_dir_all(&not_repo).unwrap();
    let other_crate = tmp.path().join("other");
    fs::create_dir_all(&other_crate).unwrap();
    fs::write(
        other_crate.join("Cargo.toml"),
        "[package]\nname = \"other-tool\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    let snippet = format!(
        r#"
VM_INIT_PREFIX="{prefix}"
VM_INIT_BIN_DIR="{bin_dir}"
VM_INIT_NO_SYMLINK="0"
VM_INIT_FORGE_URL="https://github.com"
VM_INIT_REPO="wagga40/vm-init"

# 1. Invalid directories fail cleanly
tmp_bad="$(mktemp -d)"
if build_from_repo "{not_repo}" "$tmp_bad/bin" >/dev/null 2>&1; then
  echo "expected empty dir to fail" >&2
  exit 1
fi
if build_from_repo "{other_crate}" "$tmp_bad/bin" >/dev/null 2>&1; then
  echo "expected non-vm-init Cargo.toml to fail" >&2
  exit 1
fi
rm -rf "$tmp_bad"

# 2. Valid local repo builds, validates, and installs atomically
tmp_ok="$(mktemp -d)"
build_from_repo "{repo_dir}" "$tmp_ok/vm-init"
ver="$(probe_binary_version "$tmp_ok/vm-init")"
test "$ver" = "2.3.0"
validate_binary "$tmp_ok/vm-init" "$ver"
install_binary_atomically "$tmp_ok/vm-init" "$ver"
test "$("{prefix}/bin/vm-init" --version)" = "vm-init 2.3.0"
test -L "{bin_dir}/vm-init"
rm -rf "$tmp_ok"
"#,
        prefix = prefix.display(),
        bin_dir = bin_dir.display(),
        not_repo = not_repo.display(),
        other_crate = other_crate.display(),
        repo_dir = repo_dir.display(),
    );

    let out = source_and_run(&script, &snippet, &[]);
    assert!(
        out.status.success(),
        "install.sh --from-repo check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn install_sh_inherits_parent_lock_fd_and_retires_flat_v1_artifacts() {
    let script = script_path();
    let tmp = tempdir().unwrap();
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("usr-local-sbin");
    let src_dir = tmp.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(prefix.join("state")).unwrap();
    fs::create_dir_all(prefix.join("config")).unwrap();
    fs::create_dir_all(prefix.join("modules")).unwrap();
    fs::create_dir_all(prefix.join("scripts")).unwrap();
    fs::create_dir_all(prefix.join("docs")).unwrap();
    fs::create_dir_all(prefix.join("app")).unwrap();
    fs::create_dir_all(prefix.join(".app-previous")).unwrap();
    fs::create_dir_all(prefix.join("bin")).unwrap();

    fs::write(prefix.join("config/vm-init.yml"), "apt:\n  enabled: true\n").unwrap();
    fs::write(prefix.join("state/state.env"), "last.run=ok\n").unwrap();
    fs::write(prefix.join("vm-init.yml"), "# legacy user config\n").unwrap();
    fs::write(prefix.join("vm-init.sh"), "#!/bin/sh\n").unwrap();
    fs::write(prefix.join("VERSION"), "1.10.0\n").unwrap();
    fs::write(prefix.join("README.md"), "old readme\n").unwrap();
    fs::write(prefix.join("LICENSE"), "old license\n").unwrap();
    fs::write(prefix.join("bin/yq"), "old yq\n").unwrap();
    std::os::unix::fs::symlink(
        prefix.join("modules/recover-dns.sh"),
        bin_dir.join("vm-init-recover-dns"),
    )
    .unwrap();

    let v2 = src_dir.join("vm-init-2.0.1");
    fs::write(
        &v2,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.0.1'; fi\nexit 0\n",
    )
    .unwrap();

    let snippet = format!(
        r#"
VM_INIT_PREFIX="{prefix}"
VM_INIT_BIN_DIR="{bin_dir}"
VM_INIT_NO_SYMLINK="0"
VM_INIT_FORGE_URL="https://github.com"
VM_INIT_REPO="wagga40/vm-init"

if command -v flock >/dev/null 2>&1; then
  lock_file="{prefix}/state/run.lock"
  exec 7>"$lock_file"
  flock -n 7

  # Without VM_INIT_LOCK_FD exported, a competing child must be rejected.
  if ( install_binary_atomically "{v2}" "2.0.1" ) >/dev/null 2>&1; then
    echo "expected lock contention without VM_INIT_LOCK_FD" >&2
    exit 1
  fi

  # With a bogus VM_INIT_LOCK_FD pointing to stdout (1), contention must still reject.
  if ( VM_INIT_LOCK_FD=1 install_binary_atomically "{v2}" "2.0.1" ) >/dev/null 2>&1; then
    echo "expected bogus VM_INIT_LOCK_FD to be rejected" >&2
    exit 1
  fi

  # Inheriting the held VM_INIT_LOCK_FD must succeed cleanly.
  VM_INIT_LOCK_FD=7 install_binary_atomically "{v2}" "2.0.1"
  exec 7>&-
else
  install_binary_atomically "{v2}" "2.0.1"
fi

test "$("{prefix}/bin/vm-init" --version)" = "vm-init 2.0.1"
test -L "{bin_dir}/vm-init"
test ! -e "{bin_dir}/vm-init-recover-dns" && test ! -L "{bin_dir}/vm-init-recover-dns"

for retired in app .app-previous bin/yq vm-init.sh modules scripts VERSION README.md LICENSE docs; do
  if [ -e "{prefix}/$retired" ] || [ -L "{prefix}/$retired" ]; then
    echo "expected v1 artifact to be retired: $retired" >&2
    exit 1
  fi
done

# User data and legacy vm-init.yml must remain intact.
test -f "{prefix}/config/vm-init.yml"
test -f "{prefix}/state/state.env"
test -f "{prefix}/vm-init.yml"

# Unrelated vm-init-recover-dns symlink pointing outside prefix must not be removed.
ln -s /tmp/unrelated-tool "{bin_dir}/vm-init-recover-dns"
retire_v1_artifacts "{prefix}"
test -L "{bin_dir}/vm-init-recover-dns"
"#,
        prefix = prefix.display(),
        bin_dir = bin_dir.display(),
        v2 = v2.display(),
    );

    let out = source_and_run(&script, &snippet, &[]);
    assert!(
        out.status.success(),
        "lock inheritance / flat v1 retirement check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn legacy_bridge_tarball_upgrades_v1_11_and_v1_12_in_one_step() {
    let bridge_builder =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/build-legacy-bridge.sh");
    assert!(
        bridge_builder.is_file(),
        "missing bridge builder at {}",
        bridge_builder.display()
    );

    let tmp = tempdir().unwrap();
    let dist_dir = tmp.path().join("dist");
    let build = run_bash(&[
        bridge_builder.to_str().unwrap(),
        "--version",
        "2.0.1",
        "--output-dir",
        dist_dir.to_str().unwrap(),
    ]);
    assert!(
        build.status.success(),
        "build-legacy-bridge.sh failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let tarball = dist_dir.join("vm-init.tar.gz");
    let sha_file = dist_dir.join("vm-init.tar.gz.sha256");
    assert!(tarball.is_file(), "missing vm-init.tar.gz");
    assert!(sha_file.is_file(), "missing vm-init.tar.gz.sha256");

    // Verify checksum in the exact format v1.6-v1.12 installers check.
    let sha_contents = fs::read_to_string(&sha_file).unwrap();
    let expected_hex = sha256_hex(&fs::read(&tarball).unwrap());
    assert_eq!(
        sha_contents.trim(),
        format!("{expected_hex}  vm-init.tar.gz")
    );

    // Extract with --strip-components=1 just like v1 installers do.
    let extracted = tmp.path().join("release");
    fs::create_dir_all(&extracted).unwrap();
    let untar = Command::new("tar")
        .args([
            "xzf",
            tarball.to_str().unwrap(),
            "-C",
            extracted.to_str().unwrap(),
            "--strip-components=1",
        ])
        .output()
        .expect("tar must run");
    assert!(
        untar.status.success(),
        "tar extract failed: {}",
        String::from_utf8_lossy(&untar.stderr)
    );

    for required in [
        "VERSION",
        "vm-init.sh",
        "scripts/install.sh",
        "modules/_common.sh",
        "modules/_layout.sh",
        "modules/_safety.sh",
        "modules/_config.sh",
    ] {
        assert!(
            extracted.join(required).is_file(),
            "bridge tarball missing {required}"
        );
    }
    assert_eq!(
        fs::read_to_string(extracted.join("VERSION"))
            .unwrap()
            .trim(),
        "2.0.1"
    );
    assert_eq!(
        fs::read(extracted.join("scripts/install.sh")).unwrap(),
        fs::read(script_path()).unwrap(),
        "bridge tarball must ship exact scripts/install.sh"
    );

    // Syntax-check every shell script in the bridge.
    for sh_rel in [
        "vm-init.sh",
        "scripts/install.sh",
        "modules/_common.sh",
        "modules/_layout.sh",
        "modules/_safety.sh",
        "modules/_config.sh",
    ] {
        let check = run_bash(&["-n", extracted.join(sh_rel).to_str().unwrap()]);
        assert!(
            check.status.success(),
            "bash -n failed on {sh_rel}: {}",
            String::from_utf8_lossy(&check.stderr)
        );
    }

    // Serve a mock v2.0.1 binary + sha256 over HTTP and exercise the exact v1.11/v1.12 handoff.
    let v2_bin =
        b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.0.1'; fi\nexit 0\n"
            .to_vec();
    let v2_sha = format!("{}  vm-init-linux-amd64\n", sha256_hex(&v2_bin));

    let server = Server::http("127.0.0.1:0").expect("bind mock release server");
    let addr = server.server_addr().to_ip().expect("tcp addr");
    let base_url = format!("http://{addr}");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let bin_for_thread = v2_bin.clone();
    let sha_for_thread = v2_sha.clone();

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            let Ok(Some(req)) = server.recv_timeout(std::time::Duration::from_millis(50)) else {
                continue;
            };
            match req.url() {
                "/owner/repo/releases/download/v2.0.1/vm-init-linux-amd64" => {
                    let _ = req.respond(Response::new(
                        StatusCode(200),
                        vec![],
                        Cursor::new(bin_for_thread.clone()),
                        Some(bin_for_thread.len()),
                        None,
                    ));
                }
                "/owner/repo/releases/download/v2.0.1/vm-init-linux-amd64.sha256" => {
                    let _ = req.respond(
                        Response::from_string(sha_for_thread.clone()).with_status_code(200),
                    );
                }
                _ => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
            }
        }
    });

    // Simulate a v1.11/v1.12 managed layout under <prefix>.
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("usr-local-bin");
    fs::create_dir_all(prefix.join("app/scripts")).unwrap();
    fs::create_dir_all(prefix.join("bin")).unwrap();
    fs::create_dir_all(prefix.join("config")).unwrap();
    fs::create_dir_all(prefix.join("state")).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::write(prefix.join("app/vm-init.sh"), "#!/bin/sh\necho old-v1\n").unwrap();
    fs::write(prefix.join("bin/yq"), "old-yq").unwrap();
    fs::write(
        prefix.join("config/vm-init.yml"),
        "docker:\n  enabled: true\n",
    )
    .unwrap();
    fs::write(prefix.join("state/state.env"), "last.run=v1\n").unwrap();
    std::os::unix::fs::symlink("../app/vm-init.sh", prefix.join("bin/vm-init")).unwrap();
    std::os::unix::fs::symlink(prefix.join("bin/vm-init"), bin_dir.join("vm-init")).unwrap();

    // Run exact v1.11/v1.12 sourced sequence (failing first on missing repo to verify rollback
    // leaves app intact and cleans stage, then succeeding on real mock repo).
    let flow = Command::new("bash")
        .arg("-euo")
        .arg("pipefail")
        .arg("-c")
        .arg(format!(
            r#"
VM_INIT_PREFIX="{prefix}"
VM_INIT_BIN_DIR="{bin_dir}"
VM_INIT_NO_SYMLINK="0"
VM_INIT_FORGE_URL="{base_url}"
VM_INIT_REPO="missing/repo"
VM_INIT_VERSION="v2.0.1"

source "{extracted}/modules/_common.sh"
source "{extracted}/modules/_safety.sh"

# Override only the subshell launcher so non-root/macOS test skips root+Ubuntu check
# while still running the real bundled scripts/install.sh main() verbatim.
_bridge_run_installer() {{
  local installer="$1"; shift
  (
    source "$installer"
    require_root_and_ubuntu() {{ return 0; }}
    detect_arch() {{ echo "amd64"; }}
    main "$@"
  )
}}

validate_install_prefix && acquire_run_lock && migrate_layout && preserve_legacy_config

# 1. Failed download must fail install_app, remove stage, and preserve v1 app.
STAGE=$(mktemp -d "$VM_INIT_PREFIX/.app-stage.XXXXXX")
cp -a "{extracted}/." "$STAGE/"
if install_app "$STAGE" vm-init.sh "2.0.1" >/dev/null 2>&1; then
  echo "expected install_app to fail on 404 repo" >&2
  exit 1
fi
test ! -e "$STAGE"
test -f "$VM_INIT_PREFIX/app/vm-init.sh"

# 2. Valid download upgrades directly to static v2.0.1 binary (even with held lock FD).
VM_INIT_REPO="owner/repo"
STAGE=$(mktemp -d "$VM_INIT_PREFIX/.app-stage.XXXXXX")
cp -a "{extracted}/." "$STAGE/"
if command -v flock >/dev/null 2>&1; then
  exec 8>"$VM_INIT_PREFIX/state/run.lock"
  flock -n 8
  VM_INIT_LOCK_FD=8 install_app "$STAGE" vm-init.sh "2.0.1"
  exec 8>&-
else
  install_app "$STAGE" vm-init.sh "2.0.1"
fi
link_legacy_app

test ! -e "$STAGE"
test ! -e "$VM_INIT_PREFIX/app"
test ! -e "$VM_INIT_PREFIX/bin/yq"
test -f "$VM_INIT_PREFIX/bin/vm-init" && test ! -L "$VM_INIT_PREFIX/bin/vm-init"
test "$("$VM_INIT_PREFIX/bin/vm-init" --version)" = "vm-init 2.0.1"
test "$("{bin_dir}/vm-init" --version)" = "vm-init 2.0.1"
test -f "$VM_INIT_PREFIX/config/vm-init.yml"
test -f "$VM_INIT_PREFIX/state/state.env"
"#,
            prefix = prefix.display(),
            bin_dir = bin_dir.display(),
            extracted = extracted.display(),
        ))
        .output()
        .expect("v1.12 bridge simulation must execute");

    stop.store(true, Ordering::Release);
    handle.join().unwrap();

    assert!(
        flow.status.success(),
        "v1.11/v1.12 bridge upgrade failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&flow.stdout),
        String::from_utf8_lossy(&flow.stderr)
    );

    let meta = ManagedMeta::parse(&fs::read_to_string(prefix.join(MANAGED_META_FILE)).unwrap())
        .expect("v2 managed metadata must parse");
    assert_eq!(meta.bin_dir, bin_dir);
    assert!(!meta.no_symlink);
    assert_eq!(meta.forge_url, base_url);
    assert_eq!(meta.repo, "owner/repo");
}

#[test]
fn legacy_bridge_vm_init_sh_handles_v1_10_prepare_version_help_and_handoff() {
    let bridge_builder =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/build-legacy-bridge.sh");
    let tmp = tempdir().unwrap();
    let dist_dir = tmp.path().join("dist");
    let build = run_bash(&[
        bridge_builder.to_str().unwrap(),
        "--version",
        "2.0.1",
        "--output-dir",
        dist_dir.to_str().unwrap(),
    ]);
    assert!(build.status.success());

    // Simulate a v1.10 flat install directory where v1.10 extracted the tarball over /opt/vm-init.
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("usr-local-sbin");
    fs::create_dir_all(&prefix).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    let untar = Command::new("tar")
        .args([
            "xzf",
            dist_dir.join("vm-init.tar.gz").to_str().unwrap(),
            "-C",
            prefix.to_str().unwrap(),
            "--strip-components=1",
        ])
        .output()
        .unwrap();
    assert!(untar.status.success());
    fs::write(
        prefix.join(".vm-init-managed"),
        format!("{}\n0\n", bin_dir.display()),
    )
    .unwrap();
    std::os::unix::fs::symlink(prefix.join("vm-init.sh"), bin_dir.join("vm-init")).unwrap();
    std::os::unix::fs::symlink(
        prefix.join("modules/recover-dns.sh"),
        bin_dir.join("vm-init-recover-dns"),
    )
    .unwrap();

    // Verify --version, --help, and prepare work standalone.
    let ver = run_bash(&[prefix.join("vm-init.sh").to_str().unwrap(), "--version"]);
    assert!(ver.status.success());
    assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), "vm-init 2.0.1");

    let help = run_bash(&[prefix.join("vm-init.sh").to_str().unwrap(), "--help"]);
    assert!(help.status.success());

    let prep = run_bash(&[prefix.join("vm-init.sh").to_str().unwrap(), "prepare"]);
    assert!(
        prep.status.success(),
        "prepare failed: {}",
        String::from_utf8_lossy(&prep.stderr)
    );

    if unsafe { libc::geteuid() } != 0 {
        let non_root = run_bash(&[prefix.join("vm-init.sh").to_str().unwrap(), "status"]);
        assert_eq!(non_root.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&non_root.stderr).contains("sudo vm-init"),
            "expected sudo guidance on non-root bridge run, got: {}",
            String::from_utf8_lossy(&non_root.stderr)
        );
    }

    // Serve a mock v2.0.1 binary that echoes its received args so we verify exec handoff.
    let v2_bin = b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.0.1'; exit 0; fi\nif [ \"$1\" = \"--help\" ]; then echo 'Usage: vm-init'; exit 0; fi\necho \"handoff-args:$*\"\n".to_vec();
    let v2_sha = format!("{}  vm-init-linux-amd64\n", sha256_hex(&v2_bin));

    let server = Server::http("127.0.0.1:0").expect("bind mock server");
    let addr = server.server_addr().to_ip().expect("tcp addr");
    let base_url = format!("http://{addr}");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let bin_for_thread = v2_bin.clone();
    let sha_for_thread = v2_sha.clone();

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            let Ok(Some(req)) = server.recv_timeout(std::time::Duration::from_millis(50)) else {
                continue;
            };
            match req.url() {
                "/owner/repo/releases/download/v2.0.1/vm-init-linux-amd64" => {
                    let _ = req.respond(Response::new(
                        StatusCode(200),
                        vec![],
                        Cursor::new(bin_for_thread.clone()),
                        Some(bin_for_thread.len()),
                        None,
                    ));
                }
                "/owner/repo/releases/download/v2.0.1/vm-init-linux-amd64.sha256" => {
                    let _ = req.respond(
                        Response::from_string(sha_for_thread.clone()).with_status_code(200),
                    );
                }
                _ => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
            }
        }
    });

    let handoff = Command::new("bash")
        .arg("-euo")
        .arg("pipefail")
        .arg("-c")
        .arg(format!(
            r#"
VM_INIT_FORGE_URL="{base_url}"
VM_INIT_REPO="owner/repo"
source "{prefix}/vm-init.sh"
_bridge_require_root() {{ return 0; }}
_bridge_run_installer() {{
  local installer="$1"; shift
  (
    source "$installer"
    require_root_and_ubuntu() {{ return 0; }}
    detect_arch() {{ echo "amd64"; }}
    main "$@"
  )
}}
_bridge_main "{bin_dir}/vm-init" status --json
"#,
            prefix = prefix.display(),
            bin_dir = bin_dir.display(),
        ))
        .output()
        .expect("v1.10 handoff must run");

    stop.store(true, Ordering::Release);
    handle.join().unwrap();

    let stdout = String::from_utf8_lossy(&handoff.stdout);
    let stderr = String::from_utf8_lossy(&handoff.stderr);
    assert!(
        handoff.status.success(),
        "v1.10 handoff failed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("handoff-args:status --json"),
        "expected exec into new v2 binary with forwarded args, got:\n{stdout}"
    );
    assert!(prefix.join("bin/vm-init").is_file());
    assert!(!prefix.join("vm-init.sh").exists());
    assert!(!prefix.join("modules").exists());
    assert!(!prefix.join("scripts").exists());
    assert!(!bin_dir.join("vm-init-recover-dns").exists());
    assert_eq!(
        fs::read_link(bin_dir.join("vm-init")).unwrap(),
        fs::canonicalize(&prefix).unwrap().join("bin/vm-init")
    );
}

#[test]
fn legacy_bridge_single_file_upgrades_v1_11_managed_app_bundle() {
    let bridge_builder =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/build-legacy-bridge.sh");
    let tmp = tempdir().unwrap();
    let dist_dir = tmp.path().join("dist");
    let build = run_bash(&[
        bridge_builder.to_str().unwrap(),
        "--version",
        "2.1.2",
        "--output-dir",
        dist_dir.to_str().unwrap(),
    ]);
    assert!(
        build.status.success(),
        "build-legacy-bridge.sh failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bundle = dist_dir.join("vm-init");
    let sha_file = dist_dir.join("vm-init.sha256");
    assert!(bundle.is_file(), "missing dist/vm-init bridge");
    assert!(sha_file.is_file(), "missing dist/vm-init.sha256");

    // Verify exact checksum format consumed by v1.6-v1.12 update_bundled_single_file.
    let sha_contents = fs::read_to_string(&sha_file).unwrap();
    let expected_hex = sha256_hex(&fs::read(&bundle).unwrap());
    assert_eq!(sha_contents.trim(), format!("{expected_hex}  vm-init"));

    // v1.11.1 checks `bash -n`, and v1.12.0 validate_release checks `bash -n`, `--version`, `--help`.
    let syntax = run_bash(&["-n", bundle.to_str().unwrap()]);
    assert!(
        syntax.status.success(),
        "bash -n failed on dist/vm-init: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );
    let ver = Command::new(&bundle)
        .arg("--version")
        .env_remove("VM_INIT_BUNDLED")
        .env_remove("VM_INIT_BUNDLED_VERSION")
        .env_remove("VM_INIT_VERSION")
        .env("VM_INIT_UPDATE_CHECK", "0")
        .output()
        .expect("dist/vm-init --version must run");
    assert!(ver.status.success());
    assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), "vm-init 2.1.2");

    let help = Command::new(&bundle)
        .arg("--help")
        .env_remove("VM_INIT_BUNDLED")
        .env_remove("VM_INIT_BUNDLED_VERSION")
        .env_remove("VM_INIT_VERSION")
        .env("VM_INIT_UPDATE_CHECK", "0")
        .output()
        .expect("dist/vm-init --help must run");
    assert!(help.status.success());

    let prep = Command::new(&bundle)
        .arg("prepare")
        .output()
        .expect("dist/vm-init prepare must run");
    assert!(prep.status.success());

    // Simulate the exact v1.11.1 managed bundle layout after `vm-init -u` replaces /opt/vm-init/app/vm-init.
    let prefix = tmp.path().join("opt-vm-init");
    let bin_dir = tmp.path().join("usr-local-bin");
    fs::create_dir_all(prefix.join("app")).unwrap();
    fs::create_dir_all(prefix.join("bin")).unwrap();
    fs::create_dir_all(prefix.join("config")).unwrap();
    fs::create_dir_all(prefix.join("state")).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::copy(&bundle, prefix.join("app/vm-init")).unwrap();
    fs::write(
        prefix.join("app/.vm-init-managed"),
        format!("{}\n0\n", bin_dir.display()),
    )
    .unwrap();
    fs::write(prefix.join("bin/yq"), "legacy-yq").unwrap();
    fs::write(
        prefix.join("config/vm-init.yml"),
        "docker:\n  enabled: true\n",
    )
    .unwrap();
    fs::write(prefix.join("state/state.env"), "last.run=v1.11.1\n").unwrap();
    std::os::unix::fs::symlink("../app/vm-init", prefix.join("bin/vm-init")).unwrap();
    std::os::unix::fs::symlink(prefix.join("bin/vm-init"), bin_dir.join("vm-init")).unwrap();
    std::os::unix::fs::symlink(
        prefix.join("modules/recover-dns.sh"),
        bin_dir.join("vm-init-recover-dns"),
    )
    .unwrap();

    if unsafe { libc::geteuid() } != 0 {
        let non_root = Command::new(bin_dir.join("vm-init"))
            .arg("status")
            .output()
            .expect("non-root managed bridge run must execute");
        assert_eq!(non_root.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&non_root.stderr).contains("sudo vm-init"),
            "expected sudo guidance on non-root managed bundle run, got: {}",
            String::from_utf8_lossy(&non_root.stderr)
        );
    }

    let v2_bin = b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.1.2'; exit 0; fi\nif [ \"$1\" = \"--help\" ]; then echo 'Usage: vm-init'; exit 0; fi\necho \"managed-handoff:$*\"\n".to_vec();
    let v2_sha = format!("{}  vm-init-linux-amd64\n", sha256_hex(&v2_bin));

    let server = Server::http("127.0.0.1:0").expect("bind mock server");
    let addr = server.server_addr().to_ip().expect("tcp addr");
    let base_url = format!("http://{addr}");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let bin_for_thread = v2_bin.clone();
    let sha_for_thread = v2_sha.clone();

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            let Ok(Some(req)) = server.recv_timeout(std::time::Duration::from_millis(50)) else {
                continue;
            };
            match req.url() {
                "/owner/repo/releases/download/v2.1.2/vm-init-linux-amd64" => {
                    let _ = req.respond(Response::new(
                        StatusCode(200),
                        vec![],
                        Cursor::new(bin_for_thread.clone()),
                        Some(bin_for_thread.len()),
                        None,
                    ));
                }
                "/owner/repo/releases/download/v2.1.2/vm-init-linux-amd64.sha256" => {
                    let _ = req.respond(
                        Response::from_string(sha_for_thread.clone()).with_status_code(200),
                    );
                }
                _ => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
            }
        }
    });

    let handoff = Command::new("bash")
        .arg("-euo")
        .arg("pipefail")
        .arg("-c")
        .arg(format!(
            r#"
VM_INIT_FORGE_URL="{base_url}"
VM_INIT_REPO="owner/repo"
source "{prefix}/app/vm-init"
_legacy_bundle_require_root() {{ return 0; }}
require_root_and_ubuntu() {{ return 0; }}
detect_arch() {{ echo "amd64"; }}
_legacy_bundle_main "{bin_dir}/vm-init" status --json
"#,
            prefix = prefix.display(),
            bin_dir = bin_dir.display(),
        ))
        .output()
        .expect("v1.11 managed bundle handoff must run");

    stop.store(true, Ordering::Release);
    handle.join().unwrap();

    let stdout = String::from_utf8_lossy(&handoff.stdout);
    let stderr = String::from_utf8_lossy(&handoff.stderr);
    assert!(
        handoff.status.success(),
        "v1.11 managed bundle handoff failed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("managed-handoff:status --json"),
        "expected exec into new v2 binary with forwarded args, got:\n{stdout}"
    );
    assert!(prefix.join("bin/vm-init").is_file());
    assert!(!prefix
        .join("bin/vm-init")
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!prefix.join("app").exists());
    assert!(!prefix.join("bin/yq").exists());
    assert!(!bin_dir.join("vm-init-recover-dns").exists());
    assert!(prefix.join("config/vm-init.yml").is_file());
    assert!(prefix.join("state/state.env").is_file());
    assert_eq!(
        fs::read_link(bin_dir.join("vm-init")).unwrap(),
        fs::canonicalize(&prefix).unwrap().join("bin/vm-init")
    );
    let meta = ManagedMeta::parse(&fs::read_to_string(prefix.join(MANAGED_META_FILE)).unwrap())
        .expect("v2 managed metadata must parse");
    assert_eq!(meta.bin_dir, bin_dir);
    assert!(!meta.no_symlink);
    assert_eq!(meta.forge_url, base_url);
    assert_eq!(meta.repo, "owner/repo");
}

#[test]
fn legacy_bridge_single_file_upgrades_standalone_bundle_in_place() {
    let bridge_builder =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/build-legacy-bridge.sh");
    let tmp = tempdir().unwrap();
    let dist_dir = tmp.path().join("dist");
    let build = run_bash(&[
        bridge_builder.to_str().unwrap(),
        "--version",
        "2.1.2",
        "--output-dir",
        dist_dir.to_str().unwrap(),
    ]);
    assert!(build.status.success());

    let standalone_dir = tmp.path().join("standalone-bin");
    fs::create_dir_all(&standalone_dir).unwrap();
    let standalone = standalone_dir.join("vm-init");
    fs::copy(dist_dir.join("vm-init"), &standalone).unwrap();

    let v2_bin = b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'vm-init 2.1.2'; exit 0; fi\nif [ \"$1\" = \"--help\" ]; then echo 'Usage: vm-init'; exit 0; fi\necho \"standalone-handoff:$*\"\n".to_vec();
    let v2_sha = format!("{}  vm-init-linux-amd64\n", sha256_hex(&v2_bin));

    let server = Server::http("127.0.0.1:0").expect("bind mock server");
    let addr = server.server_addr().to_ip().expect("tcp addr");
    let base_url = format!("http://{addr}");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let bin_for_thread = v2_bin.clone();
    let sha_for_thread = v2_sha.clone();

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            let Ok(Some(req)) = server.recv_timeout(std::time::Duration::from_millis(50)) else {
                continue;
            };
            match req.url() {
                "/owner/repo/releases/download/v2.1.2/vm-init-linux-amd64" => {
                    let _ = req.respond(Response::new(
                        StatusCode(200),
                        vec![],
                        Cursor::new(bin_for_thread.clone()),
                        Some(bin_for_thread.len()),
                        None,
                    ));
                }
                "/owner/repo/releases/download/v2.1.2/vm-init-linux-amd64.sha256" => {
                    let _ = req.respond(
                        Response::from_string(sha_for_thread.clone()).with_status_code(200),
                    );
                }
                _ => {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
            }
        }
    });

    // 1. Missing repo fails cleanly without clobbering the staged bridge.
    let failed = Command::new("bash")
        .arg("-euo")
        .arg("pipefail")
        .arg("-c")
        .arg(format!(
            r#"
VM_INIT_FORGE_URL="{base_url}"
VM_INIT_REPO="missing/repo"
source "{standalone}"
detect_arch() {{ echo "amd64"; }}
_legacy_bundle_main "{standalone}" status
"#,
            standalone = standalone.display(),
        ))
        .output()
        .expect("failed standalone bridge run must execute");
    assert!(!failed.status.success());
    assert_eq!(
        fs::read(&standalone).unwrap(),
        fs::read(dist_dir.join("vm-init")).unwrap()
    );

    // 2. Valid repo atomically replaces the standalone bundle in place and execs into v2.
    let handoff = Command::new("bash")
        .arg("-euo")
        .arg("pipefail")
        .arg("-c")
        .arg(format!(
            r#"
VM_INIT_FORGE_URL="{base_url}"
VM_INIT_REPO="owner/repo"
source "{standalone}"
detect_arch() {{ echo "amd64"; }}
_legacy_bundle_main "{standalone}" --list-modules
"#,
            standalone = standalone.display(),
        ))
        .output()
        .expect("standalone bridge handoff must run");

    stop.store(true, Ordering::Release);
    handle.join().unwrap();

    let stdout = String::from_utf8_lossy(&handoff.stdout);
    let stderr = String::from_utf8_lossy(&handoff.stderr);
    assert!(
        handoff.status.success(),
        "standalone bridge handoff failed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("standalone-handoff:--list-modules"),
        "expected exec into replaced standalone v2 binary, got:\n{stdout}"
    );
    assert_eq!(fs::read(&standalone).unwrap(), v2_bin);

    // Ensure no leftover staging files remain in standalone_dir.
    let entries: Vec<String> = fs::read_dir(&standalone_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["vm-init".to_string()]);
}
