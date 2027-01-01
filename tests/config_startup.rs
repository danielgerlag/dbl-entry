use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&path).unwrap();
        fs::write(path.join("init"),r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
"#).unwrap();
        Self(path)
    }

    fn launch(&self, args: &[&str]) -> Output {
        // An MCP handshake followed by EOF exits without binding a port.
        Command::new(env!("CARGO_BIN_EXE_dblentry"))
            .current_dir(&self.0)
            .stdin(fs::File::open(self.0.join("init")).unwrap())
            .arg("--mcp")
            .args(args)
            .output()
            .unwrap()
    }

    fn reject(&self, args: &[&str]) {
        let output = self.launch(args);
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{message}");
        assert!(
            message.contains("configuration") && message.contains("dblentry.toml"),
            "{message}"
        );
        assert!(!message.contains("private-value"), "{message}");
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn missing_configuration_is_optional_only_for_the_implicit_default() {
    let dir = Directory::new();
    assert!(dir.launch(&[]).status.success());
    dir.reject(&["--config", "dblentry.toml"]);
    fs::create_dir(dir.0.join("dblentry.toml")).unwrap();
    dir.reject(&[]);
}

#[test]
fn invalid_config_never_starts_in_memory() {
    let dir = Directory::new();
    for config in [
        "[storage]\nbackend='postgresql'",
        "[storage]\nbackend=''",
        "[storage]\nbacked='sqlite'",
        "[storag]\nbackend='postgres'",
        "[storage]\npostgres_url='private-value",
    ] {
        fs::write(dir.0.join("dblentry.toml"), config).unwrap();
        dir.reject(&[]);
        dir.reject(&["-c", "dblentry.toml"]);
    }
}

#[test]
fn supported_storage_settings_start_normally() {
    let dir = Directory::new();
    for backend in ["memory", "sqlite"] {
        fs::write(
            dir.0.join("dblentry.toml"),
            format!("[storage]\nbackend='{backend}'\nsqlite_path='test.db'"),
        )
        .unwrap();
        assert!(dir.launch(&["--config", "dblentry.toml"]).status.success());
        assert_eq!(dir.0.join("test.db").exists(), backend == "sqlite");
    }
}

#[test]
fn postgres_selection_and_pool_size_survive_config_loading() {
    use clap::Parser;
    use dblentry::config::{Backend, CliArgs, Config};
    let dir = Directory::new();
    let file = dir.0.join("server.toml");
    fs::write(&file, "[storage]\nbackend='postgres'\npostgres_pool_size=3").unwrap();
    let cli = CliArgs::parse_from(["dblentry".as_ref(), "--config".as_ref(), file.as_os_str()]);
    let config = Config::load(&cli).unwrap();
    assert_eq!(config.storage.backend, Backend::Postgres);
    assert_eq!(config.storage.postgres_pool_size, 3);
}

#[cfg(unix)]
#[test]
fn missing_symlink_target_is_not_an_absent_default() {
    let dir = Directory::new();
    std::os::unix::fs::symlink("missing.toml", dir.0.join("dblentry.toml")).unwrap();
    dir.reject(&[]);
}
