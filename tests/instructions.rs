use std::{fs, path::Path, process::Command};

use optmem::{settings::AppSettings, storage::FileStorage};

fn cli(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_memo"));
    command
        .env("HOME", home)
        .env_remove("OPTMEM_CONFIG")
        .env_remove("MEMORY_DIR")
        .env_remove("OPTMEM_INSTRUCTION_PATH")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME");
    command
}

#[test]
fn config_path_resolves_from_the_config_directory() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(".config/optmem/config.toml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        "instruction_path = \"../../instructions/MEMORY.md\"\n",
    )
    .unwrap();
    let settings = AppSettings::load(Some(path)).unwrap();
    assert_eq!(
        settings.instruction_path(None).unwrap(),
        Some(temp.path().join("instructions/MEMORY.md"))
    );
}

#[test]
fn empty_instruction_path_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    fs::write(&path, "instruction_path = \"\"\n").unwrap();
    assert!(AppSettings::load(Some(path)).is_err());
}

#[test]
fn every_update_refreshes_the_markdown_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = temp.path().join("session/.config/optmem/config.toml");
    let snapshot = temp.path().join("session/instructions/MEMORY.md");
    let memory = temp.path().join("session/optmem/memory");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, format!("storage_dir = \"{}\"\n", memory.display())).unwrap();

    let run = |args: &[&str]| {
        let output = cli(&home)
            .env("OPTMEM_CONFIG", &config)
            .env("OPTMEM_INSTRUCTION_PATH", &snapshot)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["init"]);
    assert!(snapshot.exists());
    run(&["note", "The build uses a bounded wake view"]);
    let text = fs::read_to_string(&snapshot).unwrap();
    assert!(text.contains("The build uses a bounded wake view"));
    assert!(text.contains("### While working: register memories (mandatory)"));
    assert!(text.contains("### When you need an old memory: search, or navigate"));
    assert!(text.contains("### If you're a subagent: skip everything above"));

    run(&["note", "Snapshots are rewritten after each note"]);
    let text = fs::read_to_string(&snapshot).unwrap();
    assert!(text.contains("Snapshots are rewritten after each note"));

    FileStorage::open(&memory).unwrap();
    run(&["config", "instruction_path=../instructions/MEMORY.md"]);
    let shown = cli(&home)
        .env("OPTMEM_CONFIG", &config)
        .arg("config")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&shown.stdout).contains("instruction"));
}

#[test]
fn env_override_resolves_from_the_working_directory() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let session = temp.path().join("session");
    fs::create_dir_all(&session).unwrap();
    let output = cli(&home)
        .current_dir(&session)
        .env("OPTMEM_INSTRUCTION_PATH", "./instructions/MEMORY.md")
        .args(["config"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains(session.join("instructions/MEMORY.md").to_str().unwrap())
    );
}
