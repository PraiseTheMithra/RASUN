use std::process::Command;

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rasun"));
    command.env_clear();
    command
}

#[test]
fn help_hides_secret_environment_values_and_explains_state_flags() {
    let output = binary()
        .env("NOSTR_KEY", "PRIVATE_NOSTR_SECRET")
        .env("REQ_PASS", "PRIVATE_REQUEST_PASSWORD")
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("--initialize"));
    assert!(text.contains("--migrate-state"));
    assert!(!text.contains("PRIVATE_NOSTR_SECRET"));
    assert!(!text.contains("PRIVATE_REQUEST_PASSWORD"));
}

#[test]
fn unsafe_startup_is_rejected_before_state_creation_or_network_work() {
    let root = std::env::temp_dir().join(format!(
        "rasun-cli-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    let cases: &[(&[&str], &str)] = &[
        (&[], "provide a stable NOSTR_KEY"),
        (&["--nostr-key", "0"], "require --demo"),
        (
            &["--demo", "--nostr-key", "0", "--address-network", "bitcoin"],
            "restricted to Signet",
        ),
        (
            &[
                "--response-delay-min-ms",
                "10",
                "--response-delay-max-ms",
                "1",
            ],
            "response delays",
        ),
        (&["--initialize", "--migrate-state"], "cannot be used with"),
    ];
    for (args, expected) in cases {
        let output = binary()
            .arg("--cache-dir")
            .arg(&root)
            .args(*args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains(expected),
            "unexpected startup error: {error}"
        );
        assert!(!root.exists());
    }
}

#[test]
fn startup_discovers_old_default_and_explicit_configuration_wins() {
    let root = std::env::temp_dir().join(format!(
        "rasun-cli-discovery-{}-{}",
        std::process::id(),
        nostr_sdk::Keys::generate().public_key()
    ));
    let legacy = root.join("cache/rasun");
    let current = root.join("state/rasun");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("state.json"), b"legacy diagnostic sentinel").unwrap();
    let run = |args: &[&str], explicit: Option<&std::path::Path>| {
        let mut cmd = binary();
        cmd.current_dir(&root)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_STATE_HOME", root.join("state"))
            .args([
                "--demo",
                "--nostr-key",
                "0",
                "--nostr-recovery-relays",
                "ws://127.0.0.1:1",
            ])
            .args(args);
        if let Some(path) = explicit {
            cmd.env("RASUN_CACHE_DIR", path);
        }
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(run(&[], None).contains("state.json is invalid"));
    assert!(!current.exists());
    std::fs::create_dir_all(&current).unwrap();
    std::fs::write(current.join("state.json"), b"current diagnostic sentinel").unwrap();
    assert!(run(&[], None).contains("state found in both"));
    assert!(run(&[], Some(&legacy)).contains("state.json is invalid"));
    // CLI override takes precedence over the environment, including an absent path.
    let missing = root.join("explicit");
    let error = run(&["--cache-dir", missing.to_str().unwrap()], Some(&legacy));
    assert!(error.contains("every configured recovery relay"), "{error}");
    assert!(!missing.join("state.json").exists());
    assert_eq!(
        std::fs::read(legacy.join("state.json")).unwrap(),
        b"legacy diagnostic sentinel"
    );
    assert_eq!(
        std::fs::read(current.join("state.json")).unwrap(),
        b"current diagnostic sentinel"
    );
    std::fs::remove_dir_all(root).unwrap();
}
