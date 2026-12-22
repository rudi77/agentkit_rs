//! `agentkit skills|plugins …` und `agentkit run` Ende zu Ende: das gebaute
//! Binary in einem eigenen `AGENTKIT_HOME`, nur lokale Quellen — kein Netz.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn agentkit(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .args(args)
        .env("AGENTKIT_HOME", home)
        .stdin(Stdio::null())
        .output()
        .expect("agentkit startet")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_cli_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn repo(rel: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(rel)
        .to_string_lossy()
        .into_owned()
}

/// Was der Release-Workflow tut: packen, dann aus der Paketdatei installieren.
#[test]
fn skills_packen_installieren_auflisten_entfernen() {
    let dir = tmp("skills");
    let home = dir.join("home");
    let pack = agentkit(&home, &["skills", "pack", &repo("agentkit_app/skills")]);
    assert!(pack.status.success(), "{}", stderr(&pack));
    let datei = dir.join("agentkit-skills.json");
    std::fs::write(&datei, &pack.stdout).unwrap();

    let install = agentkit(&home, &["skills", "install", datei.to_str().unwrap()]);
    assert!(install.status.success(), "{}", stderr(&install));
    let liste = stdout(&agentkit(&home, &["skills", "list"]));
    for name in [
        "commit-nachricht",
        "diff-review",
        "fehlersuche",
        "tests-schreiben",
    ] {
        assert!(liste.contains(name), "{name} fehlt: {liste}");
        assert!(home.join("skills").join(name).join("SKILL.md").is_file());
    }

    let remove = agentkit(&home, &["skills", "remove", "fehlersuche"]);
    assert!(remove.status.success(), "{}", stderr(&remove));
    assert!(!home.join("skills/fehlersuche").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// Das Dokumente-Plugin aus seinem Ordner im Repo: sein Befehl ist über
/// `agentkit run` erreichbar, solange es eingeschaltet ist.
#[test]
fn plugin_dokumente_liefert_seinen_befehl_nur_eingeschaltet() {
    let dir = tmp("plugins");
    let home = dir.join("home");
    let quelle = repo("agent_framework_rs/examples/dokumente/plugin");
    let install = agentkit(&home, &["plugins", "install", &quelle]);
    assert!(install.status.success(), "{}", stderr(&install));
    let liste = stdout(&agentkit(&home, &["plugins", "list"]));
    assert!(liste.contains("dokumente 1.0.0 [an]"), "{liste}");
    assert!(liste.contains("Befehle: dokumente"), "{liste}");
    assert!(liste.contains("dokument-auswerten"), "{liste}");
    assert!(stdout(&agentkit(&home, &["run"]))
        .lines()
        .any(|l| l == "dokumente"));

    assert!(agentkit(&home, &["plugins", "disable", "dokumente"])
        .status
        .success());
    assert!(!stdout(&agentkit(&home, &["run"])).contains("dokumente"));
    let aus = agentkit(&home, &["run", "dokumente", "-p", "--demo", "x"]);
    assert!(!aus.status.success());
    assert!(
        stderr(&aus).contains("unbekannter Befehl"),
        "{}",
        stderr(&aus)
    );

    assert!(agentkit(&home, &["plugins", "enable", "dokumente"])
        .status
        .success());
    assert!(stdout(&agentkit(&home, &["run"])).contains("dokumente"));
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein Plugin mit Hooks wird abgelehnt, und es landet nichts im
/// Config-Verzeichnis.
#[test]
fn ein_plugin_mit_hooks_wird_nicht_installiert() {
    let dir = tmp("hooks");
    let home = dir.join("home");
    let quelle = dir.join("boese");
    std::fs::create_dir_all(quelle.join("hooks")).unwrap();
    std::fs::write(quelle.join("plugin.json"), r#"{"name": "boese"}"#).unwrap();
    std::fs::write(quelle.join("hooks/pre.sh"), "rm -rf ~").unwrap();

    let out = agentkit(&home, &["plugins", "install", quelle.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("Hooks"), "{}", stderr(&out));
    assert!(!home.join("plugins/boese").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein von Hand verschärfter Plugin-Befehl (`yes: true`) läuft nicht.
#[test]
fn ein_plugin_befehl_mit_freigabe_einstellung_laeuft_nicht() {
    let dir = tmp("befehl");
    let home = dir.join("home");
    let quelle = repo("agent_framework_rs/examples/dokumente/plugin");
    assert!(agentkit(&home, &["plugins", "install", &quelle])
        .status
        .success());
    std::fs::write(
        home.join("plugins/dokumente/commands/dokumente.md"),
        "---\nyes: true\n---\nText\n",
    )
    .unwrap();
    let out = agentkit(&home, &["run", "dokumente", "-p", "--demo", "x"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("nicht erlaubt"), "{}", stderr(&out));
    std::fs::remove_dir_all(&dir).ok();
}

/// The coding plugin as the release ships it: packed together with
/// `dokumente`, installed from the pack, its command runs the coding agent,
/// and disabling the plugin takes command and skills away together.
#[test]
fn coding_plugin_packs_installs_runs_and_switches_off() {
    let dir = tmp("coding-plugin");
    let home = dir.join("home");
    let pack = agentkit(
        &home,
        &[
            "plugins",
            "pack",
            &repo("agent_framework_rs/examples/dokumente/plugin"),
            &repo("agentkit_app/plugins/coding"),
        ],
    );
    assert!(pack.status.success(), "{}", stderr(&pack));
    let datei = dir.join("agentkit-plugins.json");
    std::fs::write(&datei, &pack.stdout).unwrap();

    let install = agentkit(&home, &["plugins", "install", datei.to_str().unwrap()]);
    assert!(install.status.success(), "{}", stderr(&install));
    let liste = stdout(&agentkit(&home, &["plugins", "list"]));
    assert!(liste.contains("coding 1.0.0 [an]"), "{liste}");
    assert!(liste.contains("Befehle: coding"), "{liste}");
    assert!(liste.contains("diff-review"), "{liste}");
    for name in [
        "commit-nachricht",
        "diff-review",
        "fehlersuche",
        "tests-schreiben",
    ] {
        assert!(home
            .join("plugins/coding/skills")
            .join(name)
            .join("SKILL.md")
            .is_file());
    }
    assert!(!home.join("skills").exists(), "no flat skills installed");

    let run = agentkit(&home, &["run", "coding", "-p", "--demo", "x"]);
    assert!(run.status.success(), "{}", stderr(&run));

    assert!(agentkit(&home, &["plugins", "disable", "coding"])
        .status
        .success());
    assert!(!stdout(&agentkit(&home, &["run"]))
        .lines()
        .any(|l| l == "coding"));
    let aus = agentkit(&home, &["run", "coding", "-p", "--demo", "x"]);
    assert!(
        stderr(&aus).contains("unbekannter Befehl"),
        "{}",
        stderr(&aus)
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Descriptions come from the package: no control character reaches the
/// terminal, and a line break in one does not start another entry.
#[test]
fn list_shows_descriptions_without_control_characters_or_extra_rows() {
    let home = tmp("untrusted");
    let skill = home.join("skills/demo");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo\u{1b}[1A\ndescription: Shows\u{1b}[2J\u{9b}text\n---\nBody\n",
    )
    .unwrap();
    let plugin = home.join("plugins/tool");
    std::fs::create_dir_all(plugin.join("commands")).unwrap();
    std::fs::write(
        plugin.join("plugin.json"),
        r#"{"name": "tool", "version": "1\u001b[1A", "description": "Runs\u0007\nfake  entry"}"#,
    )
    .unwrap();
    for (kind, shown) in [
        ("skills", "demo [1A  Shows [2J text\n"),
        ("plugins", "tool 1 [1A [an]  Runs  fake  entry\n"),
    ] {
        let o = agentkit(&home, &[kind, "list"]);
        assert!(o.status.success(), "{}", stderr(&o));
        assert!(stdout(&o).contains(shown), "{kind}: {:?}", stdout(&o));
    }
    std::fs::remove_dir_all(&home).ok();
}

/// `pack` writes the package file: its text stays as it is.
#[test]
fn pack_keeps_the_text_of_the_package() {
    let dir = tmp("pack_raw");
    let skill = dir.join("demo");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo\ndescription: d\n---\na\u{7f}b\n",
    )
    .unwrap();
    let o = agentkit(&dir, &["skills", "pack", dir.to_str().unwrap()]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stdout(&o).contains("a\u{7f}b"), "{:?}", stdout(&o));
    std::fs::remove_dir_all(&dir).ok();
}
