//! Set CODEX_SWITCH_CODEX_BINARY to an absolute Codex CLI executable and NO_PROXY=127.0.0.1.
//! Run `cargo test --offline --test relay_catalog_e2e -- --ignored --nocapture`.

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use codex_switch::codex_config::provider_id_for_profile;
use codex_switch::paths::AppPaths;
use codex_switch::profiles::ProfileStore;
use codex_switch::transaction::{ConflictPolicy, TransactionManager};
use codex_switch::v2::{AppService, ModelLookup, ProfileApplyState, ProfileDraft, ProfileSummary};
use serde_json::{Value, json};
use tiny_http::{Method, Response, Server};

const A: [&str; 3] = ["deepseek-v4-flash", "glm-5.3", "qwen3.8-max"];
const B: [&str; 2] = ["relay-b-1", "relay-b-2"];

#[test]
#[ignore = "requires a local Codex CLI with app-server support"]
fn discovered_lists_are_isolated_across_switches() {
    let app = Fixture::new();
    let a = app.save("a", A[1], &A);
    assert_eq!(app.apply(&a, &A), A[1]);
    let b = app.save("b", B[1], &B);
    assert_eq!(app.apply(&b, &B), B[1]);
    assert_eq!(app.apply(&a, &A), A[1]);
}

#[test]
#[ignore = "requires a local Codex CLI with app-server support"]
fn reapplying_a_changed_default_updates_the_model_picker() {
    let app = Fixture::new();
    let a = app.save("a", A[1], &A);
    assert_eq!(app.apply(&a, &A), A[1]);
    let before = app.manager.live_revision().unwrap();
    let edited = app
        .service
        .update_profile(
            a.id.clone(),
            ProfileDraft {
                name: a.name,
                base_url: a.base_url,
                api_key: None,
                clear_api_key: false,
                model: A[2].into(),
                review_model: None,
                fetched_models: None,
            },
        )
        .unwrap();
    assert_eq!(edited.model, A[2]);
    assert_eq!(edited.apply_state, ProfileApplyState::PendingChanges);
    assert_eq!(app.manager.live_revision().unwrap(), before);
    assert!(!app.service.check_applied(a.id).unwrap());
    let picker_default = app.apply(&edited, &A);

    // Check the subsequent switch even if the picker disagrees with config/read.
    let b = app.save("b", B[1], &B);
    assert_eq!(app.apply(&b, &B), B[1]);
    assert_eq!(app.apply(&edited, &A), A[2]);
    assert_eq!(
        picker_default, A[2],
        "model/list isDefault immediately after reapply"
    );
}

#[test]
#[ignore = "requires a local Codex CLI with app-server support"]
fn a_manual_only_model_does_not_follow_the_next_relay() {
    let app = Fixture::new();
    let a = app.save("a", A[1], &A);
    assert_eq!(app.apply(&a, &A), A[1]);
    let manual = app.save("manual", "relay-b-only", &[]);
    assert_eq!(app.apply(&manual, &["relay-b-only"]), "relay-b-only");
    assert_eq!(app.apply(&a, &A), A[1]);
}

struct Fixture {
    _home: tempfile::TempDir,
    paths: AppPaths,
    service: AppService,
    manager: TransactionManager,
    server: Server,
}

#[cfg(windows)]
impl Drop for Fixture {
    fn drop(&mut self) {
        // Windows can briefly keep the app-server files open after exit. A sharing
        // violation would otherwise prevent TempDir from removing the entire fixture.
        let dir = self._home.path().join(".codex");
        for _ in 0..20 {
            match std::fs::remove_dir_all(&dir) {
                Err(e) if e.raw_os_error() == Some(32) => thread::sleep(Duration::from_millis(25)),
                _ => break,
            }
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let paths = AppPaths::from_home(home.path());
        Self {
            _home: home,
            service: AppService::with_paths(paths.clone(), paths.clone()),
            manager: TransactionManager::new(paths.clone()),
            paths,
            server: Server::http("127.0.0.1:0").unwrap(),
        }
    }

    fn save(&self, name: &str, default: &str, ids: &[&str]) -> ProfileSummary {
        let first = !self.paths.profiles.exists();
        let base_url = format!(
            "http://{}/{name}/v1",
            self.server.server_addr().to_ip().unwrap()
        );
        let key = format!("sk-fake-{name}");
        let before = self.manager.live_revision().unwrap();
        let fetched_models = (!ids.is_empty()).then(|| {
            let lookup = ModelLookup {
                base_url: base_url.clone(),
                api_key: Some(key.clone()),
                clear_api_key: false,
            };
            let found = thread::scope(|scope| {
                scope.spawn(|| {
                    let req = self
                        .server
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap()
                        .unwrap();
                    assert_eq!(req.method(), &Method::Get);
                    assert_eq!(req.url(), format!("/{name}/v1/models"));
                    assert!(req.headers().iter().any(|h| {
                        h.field.equiv("Authorization")
                            && h.value.as_str() == format!("Bearer {key}")
                    }));
                    let data: Vec<_> = ids.iter().map(|id| json!({"id": id})).collect();
                    req.respond(Response::from_string(json!({"data": data}).to_string()))
                        .unwrap();
                });
                self.service.refresh_models(None, lookup).unwrap().models
            });
            assert_eq!(found, ids);
            assert!(found.iter().any(|id| id == default));
            found
        });
        if first {
            assert!(!self.paths.profiles.exists() && !self.paths.model_cache_dir.exists());
        }
        let saved = self
            .service
            .create_profile(ProfileDraft {
                name: name.into(),
                base_url,
                api_key: Some(key),
                clear_api_key: false,
                model: default.into(),
                review_model: None,
                fetched_models,
            })
            .unwrap();
        assert_eq!(self.manager.live_revision().unwrap(), before);
        assert_eq!(
            self.service
                .load_model_cache(saved.id.clone())
                .unwrap()
                .models,
            ids
        );
        saved
    }

    // Reload the saved profile and use the desktop transaction without process detection.
    fn apply(&self, profile: &ProfileSummary, expected: &[&str]) -> String {
        let id = profile.id.parse().unwrap();
        let saved = ProfileStore::new(&self.paths.profiles).load().unwrap();
        let activation = saved.get(id).unwrap().activation().unwrap();
        let outcome = self
            .manager
            .apply(&activation, ConflictPolicy::Overwrite)
            .unwrap();
        assert_eq!(outcome.state.active_profile_id, Some(id));
        assert!(self.service.check_applied(profile.id.clone()).unwrap());

        let (config, list) = codex_snapshot(&self.paths);
        assert_eq!(config["model_provider"], provider_id_for_profile(id));
        assert_eq!(config["model"], profile.model);
        assert!(list["nextCursor"].is_null());
        let models = list["data"].as_array().unwrap();
        let mut ids: Vec<_> = models.iter().map(|m| m["id"].as_str().unwrap()).collect();
        let defaults: Vec<_> = models
            .iter()
            .filter(|m| m["isDefault"] == true)
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        println!(
            "{}: config/read model={}, model/list={ids:?}, isDefault={defaults:?}",
            profile.name, config["model"]
        );
        assert!(
            models
                .iter()
                .all(|m| m["hidden"] == false && m["id"] == m["model"])
        );
        ids.sort_unstable();
        assert_eq!(ids, expected, "model/list for {}", profile.name);
        assert_eq!(defaults.len(), 1);
        defaults[0].to_owned()
    }
}

/// Own only the process spawned by this test, including during RPC failures and unwinding.
struct AppServer(Child);

impl Drop for AppServer {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match self.0.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                _ => break,
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Restart against the same temporary home for each snapshot so Codex must reload the files.
fn codex_snapshot(paths: &AppPaths) -> (Value, Value) {
    let binary = PathBuf::from(
        env::var_os("CODEX_SWITCH_CODEX_BINARY").expect("set CODEX_SWITCH_CODEX_BINARY"),
    );
    assert!(binary.is_absolute() && binary.is_file());
    let mut command = Command::new(binary);
    command.env_clear().current_dir(&paths.home_dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command
            .env("SystemRoot", env::var_os("SystemRoot").unwrap())
            .creation_flags(0x08000000);
    }
    for name in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
        command.env(name, &paths.home_dir);
    }
    let scratch = tempfile::tempdir_in(&paths.home_dir).unwrap();
    for name in ["TEMP", "TMP", "TMPDIR"] {
        command.env(name, scratch.path());
    }
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env(name, "http://127.0.0.1:1");
    }
    command
        .env("NO_PROXY", "127.0.0.1")
        .env("CODEX_HOME", &paths.codex_dir)
        .env("CODEX_SQLITE_HOME", &paths.codex_dir)
        .env(
            "CODEX_SYSTEM_CONFIG_PATH",
            paths.home_dir.join("system.toml"),
        )
        .env(
            "CODEX_MANAGED_CONFIG_PATH",
            paths.home_dir.join("managed.toml"),
        )
        .args(["app-server", "--listen", "stdio://"])
        .args([
            "-c",
            "check_for_update_on_startup=false",
            "-c",
            "analytics.enabled=false",
        ])
        .args(["-c", r#"chatgpt_base_url="http://127.0.0.1:1""#])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());

    thread::scope(|scope| {
        // Keep the guard inside the scope so it closes the pipe before the reader is joined.
        let mut server = AppServer(command.spawn().unwrap());
        let output = server.0.stdout.take().unwrap();
        let input = server.0.stdin.as_mut().unwrap();
        let (tx, rx) = mpsc::channel();
        scope.spawn(move || {
            for line in BufReader::new(output).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut rpc = |id: u32, method: &str, params: Value| {
            let message = json!({"id": id, "method": method, "params": params});
            writeln!(input, "{message}").unwrap();
            loop {
                let line = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|err| panic!("waiting for {method}: {err}"))
                    .unwrap();
                let mut msg: Value = serde_json::from_str(&line).unwrap();
                if msg["id"] == id {
                    assert!(msg["error"].is_null(), "{method}: {}", msg["error"]);
                    if method == "initialize" {
                        writeln!(input, "{}", json!({"method":"initialized"})).unwrap();
                    }
                    return msg["result"].take();
                }
            }
        };
        let info = json!({"name": "relay_catalog_test", "version": "1"});
        rpc(1, "initialize", json!({"clientInfo": info}));
        let config = rpc(2, "config/read", json!({}))["config"].take();
        let list = rpc(3, "model/list", json!({"includeHidden": true}));
        (config, list)
    })
}
