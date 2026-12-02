use flate2::Compression;
use flate2::write::GzEncoder;
use git2::{IndexAddOption, Repository, Signature};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::tempdir;

fn rz_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rz")
}

fn rz_cmd(xdg: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(rz_bin());
    cmd.env("XDG_CONFIG_HOME", xdg)
        .env("HOME", home)
        .env_remove("RZ_CONFIG")
        .env_remove("VISUAL")
        .env_remove("EDITOR");
    cmd
}

fn create_bare_plugin_repo(base: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let bare_dir = base.join(format!("{name}.git"));
    let seed_dir = base.join(format!("{name}-seed"));

    let bare = Repository::init_bare(&bare_dir).unwrap();
    bare.set_head("refs/heads/main").unwrap();

    let seed = Repository::init(&seed_dir).unwrap();
    seed.set_head("refs/heads/main").unwrap();
    seed.remote("origin", bare_dir.to_str().unwrap()).unwrap();

    for (rel, content) in files {
        let p = seed_dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
    }

    let mut idx = seed.index().unwrap();
    idx.add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .unwrap();
    idx.write().unwrap();
    let tree_id = idx.write_tree().unwrap();
    let tree = seed.find_tree(tree_id).unwrap();
    let sig = Signature::now("Test", "test@example.com").unwrap();
    seed.commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[])
        .unwrap();

    seed.find_remote("origin")
        .unwrap()
        .push(&["refs/heads/main:refs/heads/main"], None)
        .unwrap();

    bare_dir
}

fn output_text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn rz_home_respects_xdg_and_falls_back_to_home() {
    let tmp = tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    let home = tmp.path().join("home");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&home).unwrap();

    let out_xdg = rz_cmd(&xdg, &home).arg("home").output().unwrap();
    assert!(out_xdg.status.success());
    let (stdout, _) = output_text(&out_xdg);
    assert_eq!(stdout.trim(), xdg.join(".rz").to_string_lossy());

    let out_home = Command::new(rz_bin())
        .env_remove("XDG_CONFIG_HOME")
        .env("HOME", &home)
        .arg("home")
        .output()
        .unwrap();
    assert!(out_home.status.success());
    let (stdout, _) = output_text(&out_home);
    assert_eq!(stdout.trim(), home.join(".rz").to_string_lossy());
}

#[test]
fn rz_config_works_for_sync_init_list_and_config() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    let home = tmp.path().join("home");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&home).unwrap();

    let src_repo = create_bare_plugin_repo(
        tmp.path(),
        "hello-src",
        &[("hello.plugin.zsh", "echo hello\n")],
    );
    let fpath_repo = create_bare_plugin_repo(
        tmp.path(),
        "hello-fpath",
        &[("completions/_hello", "#compdef hello\n")],
    );

    let custom_cfg = tmp.path().join("dotfiles/rz/custom.toml");
    fs::create_dir_all(custom_cfg.parent().unwrap()).unwrap();
    fs::write(
        &custom_cfg,
        format!(
            r#"
[[plugins]]
source = "{src}"
repo = "local/hello-src"
type = "source"
file = "hello.plugin.zsh"

[[plugins]]
source = "{fpath}"
repo = "local/hello-fpath"
type = "fpath"
fpath_dirs = ["completions"]
"#,
            src = src_repo.display(),
            fpath = fpath_repo.display(),
        ),
    )
    .unwrap();

    // 1. rz sync
    let sync_out = rz_cmd(&xdg, &home)
        .env("RZ_CONFIG", &custom_cfg)
        .arg("sync")
        .output()
        .unwrap();
    let (_, sync_err) = output_text(&sync_out);
    assert!(sync_out.status.success(), "sync failed: {sync_err}");
    assert!(xdg.join(".rz/plugins/local__hello-src").exists());
    assert!(xdg.join(".rz/plugins/local__hello-fpath").exists());

    // 2. rz init
    let init_out = rz_cmd(&xdg, &home)
        .env("RZ_CONFIG", &custom_cfg)
        .arg("init")
        .output()
        .unwrap();
    let (init_stdout, init_stderr) = output_text(&init_out);
    assert!(init_out.status.success(), "init failed: {init_stderr}");
    let expected_fpath = fs::canonicalize(xdg.join(".rz/repos/local__hello-fpath/completions"))
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        init_stdout.contains(&format!("fpath=('{expected_fpath}' $fpath)")),
        "unexpected init output: {init_stdout}"
    );

    // 3. rz list
    let list_out = rz_cmd(&xdg, &home)
        .env("RZ_CONFIG", &custom_cfg)
        .arg("list")
        .output()
        .unwrap();
    let (list_stdout, list_stderr) = output_text(&list_out);
    assert!(list_out.status.success(), "list failed: {list_stderr}");
    assert!(
        list_stdout.contains("local/hello-src"),
        "list: {list_stdout}"
    );
    assert!(
        list_stdout.contains("local/hello-fpath"),
        "list: {list_stdout}"
    );
    assert!(list_stdout.contains("completions"), "list: {list_stdout}");

    // 4. rz config (with argument-bearing EDITOR)
    let log_file = tmp.path().join("editor-args.txt");
    let fake_editor = tmp.path().join("fake-editor.sh");
    fs::write(
        &fake_editor,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
            log_file.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    fs::set_permissions(&fake_editor, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_out = rz_cmd(&xdg, &home)
        .env("RZ_CONFIG", &custom_cfg)
        .env("EDITOR", format!("{} --wait", fake_editor.display()))
        .arg("config")
        .output()
        .unwrap();
    let (_, cfg_err) = output_text(&cfg_out);
    assert!(cfg_out.status.success(), "config failed: {cfg_err}");

    let recorded = fs::read_to_string(&log_file).unwrap();
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(lines, vec!["--wait", custom_cfg.to_str().unwrap()]);
}

#[test]
fn rz_config_supports_relative_path() {
    let tmp = tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("workspace");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(workdir.join("sub")).unwrap();

    fs::write(
        workdir.join("sub/my-rz.toml"),
        r#"
[[plugins]]
source = "github"
repo = "zsh-users/zsh-autosuggestions"
type = "source"
"#,
    )
    .unwrap();

    let out = rz_cmd(&xdg, &home)
        .current_dir(&workdir)
        .env("RZ_CONFIG", "sub/my-rz.toml")
        .arg("init")
        .output()
        .unwrap();
    let (stdout, stderr) = output_text(&out);
    assert!(out.status.success(), "init failed: {stderr}");
    assert!(stdout.contains("# rat-zsh init"));
}

#[test]
fn rz_config_nonexistent_path_does_not_create_parent_dirs() {
    let tmp = tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    let home = tmp.path().join("home");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&home).unwrap();

    let missing_parent = tmp.path().join("should_not_exist");
    let missing_cfg = missing_parent.join("nested/config.toml");

    for subcmd in ["init", "sync", "list"] {
        let out = rz_cmd(&xdg, &home)
            .env("RZ_CONFIG", &missing_cfg)
            .arg(subcmd)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "{subcmd} should fail for missing config"
        );
        let (_, stderr) = output_text(&out);
        assert!(stderr.contains("config not found"), "{subcmd}: {stderr}");
        assert!(
            !missing_parent.exists(),
            "{subcmd} must not create parent directories for missing RZ_CONFIG"
        );
    }

    // `rz config` launches editor without creating missing parent directories
    let out = rz_cmd(&xdg, &home)
        .env("RZ_CONFIG", &missing_cfg)
        .env("EDITOR", "true")
        .arg("config")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!missing_parent.exists());
}

#[test]
fn rz_config_empty_or_blank_falls_back_to_default() {
    let tmp = tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    let home = tmp.path().join("home");
    let rz_home = xdg.join(".rz");
    fs::create_dir_all(&rz_home).unwrap();
    fs::create_dir_all(&home).unwrap();

    fs::write(
        rz_home.join("config.toml"),
        r#"
[[plugins]]
source = "github"
repo = "olets/zsh-abbr"
"#,
    )
    .unwrap();

    for blank in ["", "   ", "\t "] {
        let out = rz_cmd(&xdg, &home)
            .env("RZ_CONFIG", blank)
            .arg("init")
            .output()
            .unwrap();
        let (stdout, stderr) = output_text(&out);
        assert!(
            out.status.success(),
            "init with RZ_CONFIG={blank:?} failed: {stderr}"
        );
        assert!(stdout.contains("# rat-zsh init"));
    }
}

#[test]
fn rz_config_directory_path_returns_clear_error() {
    let tmp = tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    let home = tmp.path().join("home");
    let dir_as_cfg = tmp.path().join("not-a-file");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&dir_as_cfg).unwrap();

    for subcmd in ["init", "sync", "list", "config"] {
        let out = rz_cmd(&xdg, &home)
            .env("RZ_CONFIG", &dir_as_cfg)
            .env("EDITOR", "true")
            .arg(subcmd)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "{subcmd} must fail when RZ_CONFIG is a directory"
        );
        let (_, stderr) = output_text(&out);
        assert!(
            stderr.contains("is a directory") && stderr.contains("RZ_CONFIG"),
            "{subcmd} stderr did not explain directory error: {stderr}"
        );
    }
}

fn find_zsh() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join("zsh");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[test]
fn install_zsh_rejects_directory_rz_config_and_falls_back_on_blank() {
    let Some(zsh) = find_zsh() else {
        eprintln!("skipping install.zsh integration test: zsh not found in PATH");
        return;
    };

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let script_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.zsh");
    let tmp = tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    let home = tmp.path().join("home");
    let dir_cfg = tmp.path().join("config-dir");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&dir_cfg).unwrap();

    // 1. Directory path in RZ_CONFIG fails immediately with a clear error
    for bad in [
        dir_cfg.to_string_lossy().into_owned(),
        format!("{}/", tmp.path().join("trailing-slash").display()),
    ] {
        let out = Command::new(&zsh)
            .arg(&script_path)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("HOME", &home)
            .env("RZ_CONFIG", &bad)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "install.zsh must fail for RZ_CONFIG={bad:?}"
        );
        let (_, stderr) = output_text(&out);
        assert!(
            stderr.contains("RZ_CONFIG") && stderr.contains("directory"),
            "unexpected stderr for {bad:?}: {stderr}"
        );
    }

    // 2. Whitespace-only RZ_CONFIG falls back to $RZ_HOME/config.toml (offline mock curl)
    let os = match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "macos",
        _ => return,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        _ => return,
    };

    let asset_name = format!("rz-v9.9.9-{os}-{arch}.tar.gz");
    let fixtures = tmp.path().join("fixtures");
    fs::create_dir_all(&fixtures).unwrap();

    let fake_rz = fixtures.join("rz");
    fs::write(&fake_rz, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&fake_rz, fs::Permissions::from_mode(0o755)).unwrap();

    let archive_path = fixtures.join(&asset_name);
    {
        let gz = GzEncoder::new(
            fs::File::create(&archive_path).unwrap(),
            Compression::default(),
        );
        let mut ar = tar::Builder::new(gz);
        ar.append_path_with_name(&fake_rz, format!("rz-v9.9.9-{os}-{arch}/rz"))
            .unwrap();
        ar.into_inner().unwrap().finish().unwrap();
    }

    let archive_bytes = fs::read(&archive_path).unwrap();
    let digest = hex::encode(Sha256::digest(&archive_bytes));
    let sums_path = fixtures.join("SHA256SUMS.txt");
    fs::write(&sums_path, format!("{digest}  {asset_name}\n")).unwrap();

    let api_json_path = fixtures.join("release.json");
    fs::write(
        &api_json_path,
        format!(
            r#"{{
  "tag_name": "v9.9.9",
  "assets": [
    {{"name": "{asset_name}", "browser_download_url": "https://mock.local/{asset_name}"}},
    {{"name": "SHA256SUMS.txt", "browser_download_url": "https://mock.local/SHA256SUMS.txt"}}
  ]
}}"#
        ),
    )
    .unwrap();

    // Fake curl that serves local fixture files and prints HTTP status when -w is passed
    let mock_bin = tmp.path().join("mock-bin");
    fs::create_dir_all(&mock_bin).unwrap();
    let fake_curl = mock_bin.join("curl");
    fs::write(
        &fake_curl,
        format!(
            r#"#!/bin/sh
out=""
write_code=0
url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -D) : > "$2"; shift 2 ;;
    -H|--connect-timeout|--max-time) shift 2 ;;
    -w) write_code=1; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
case "$url" in
  *releases/latest*) src="{api}" ;;
  *SHA256SUMS.txt*)  src="{sums}" ;;
  *.tar.gz*)         src="{archive}" ;;
  *) exit 22 ;;
esac
if [ -n "$out" ]; then
  cp "$src" "$out"
else
  cat "$src"
fi
if [ "$write_code" -eq 1 ]; then
  printf '200'
fi
"#,
            api = api_json_path.display(),
            sums = sums_path.display(),
            archive = archive_path.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    fs::set_permissions(&fake_curl, fs::Permissions::from_mode(0o755)).unwrap();

    let run_cwd = tmp.path().join("run-cwd");
    fs::create_dir_all(&run_cwd).unwrap();

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_entries = vec![mock_bin];
    path_entries.extend(std::env::split_paths(&orig_path));
    let new_path = std::env::join_paths(path_entries).unwrap();

    let out = Command::new(&zsh)
        .arg(&script_path)
        .current_dir(&run_cwd)
        .env("PATH", new_path)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("HOME", &home)
        .env("RZ_CONFIG", "   ")
        .output()
        .unwrap();
    let (stdout, stderr) = output_text(&out);
    assert!(
        out.status.success(),
        "install.zsh failed on blank RZ_CONFIG:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        xdg.join(".rz/config.toml").is_file(),
        "expected fallback sample config at $RZ_HOME/config.toml"
    );
    assert!(
        !run_cwd.join("   ").exists(),
        "must not create whitespace-named file in cwd"
    );
}
