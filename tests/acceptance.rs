use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

fn write(root: &Path, file: &str, data: Value) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data.to_string()).unwrap();
}

fn run(root: &Path, args: &[&str], code: i32) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_template-engine"))
        .current_dir(root)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .args(args)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(code), "{result:?}");
    if args[0] != "plan" {
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(output.lines().all(|line| matches!(
            line,
            "compliant"
                | "dependencies resolved"
                | "dependencies verified"
                | "installed change"
                | "apply complete"
                | "drift detected; run plan privately for details"
        )));
        if code != 2 {
            assert!(result.stderr.is_empty());
        }
    }
    String::from_utf8(if code == 2 {
        result.stderr
    } else {
        result.stdout
    })
    .unwrap()
}

fn apply(root: &Path, plan: &str, code: i32) {
    run(
        root,
        &["apply", "--expect", plan.split_whitespace().last().unwrap()],
        code,
    );
}

#[test]
fn reviewed_bundle() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let base = root.join("base");
    let addon = root.join("addon");
    let target = root.join("target");
    let run = |args: &[&str], code| run(&target, args, code);
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&base)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    write(
        &base,
        ".template-engine/exports.json",
        json!({"schema":1,"modules":{
            "core":"src/base", "ci/a":"a", "ci/b":"b"
        }}),
    );
    fs::write(base.join(".template-engine/manifest.json"), "not even JSON").unwrap();
    write(
        &base,
        "src/base/module.json",
        json!({"schema":2,"outputs":[
            {"id":"checks","path":"README.md","file":"text",
             "region":{"begin":"BEGIN","end":"END"},"slots":["tool"]},
            {"id":"config","path":"config","file":"text"},
            {"id":"skip","path":"client/config","file":"text"},
            {"id":"env","path":"local.env","file":"text"}
        ]}),
    );
    fs::write(base.join("src/base/text"), "Run {{slot:tool}}.\n").unwrap();
    for name in ["a", "b"] {
        write(
            &base,
            &format!("{name}/module.json"),
            json!({"schema":2,"imports":["self:core"],
            "outputs":[{"id":"extra","extend":"self:core:checks#tool","file":"extra"}]}),
        );
        fs::write(base.join(name).join("extra"), name).unwrap();
    }
    git(&["init", "-q"]);
    git(&["add", "."]);
    let commit = || {
        git(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qam",
            "base",
        ])
    };
    commit();
    let rev = git(&["rev-parse", "HEAD"]);
    let private = json!({"schema":2,"outputs":[
        {"id":"tool","extend":"base:core:checks#tool","file":"command"},
        {"id":"override","replace":"base:core:config","file":"command"}
    ]});
    write(
        &addon,
        ".template-engine/exports.json",
        json!({"schema":1,"sources":{"base":{"git":format!("file://{}",base.display())}},"modules":{"tools":"."}}),
    );
    write(&addon, "module.json", private.clone());
    let payload = addon.join("command");
    let body = "./check";
    fs::write(&payload, body).unwrap();
    write(
        &target,
        ".template-engine/manifest.json",
        json!({
        "schema":2,"exclude":["client/","local.env"],"sources":{
            "base":{"git":format!("file://{}",base.display())},"addon":{"path":"../addon"}
        },"imports":["base:ci/b","base:ci/a","addon:tools"]}),
    );
    let readme = target.join("README.md");
    let config = target.join("config");
    let original = "Title\nBEGIN\nold\nEND\nNotes";
    fs::write(&readme, original).unwrap();
    fs::write(&config, "edited").unwrap();
    fs::create_dir(target.join("client")).unwrap();
    fs::write(target.join("client/config"), "keep").unwrap();
    let lock = target.join(".template-engine/lock.json");
    run(&["check"], 2);
    run(&["fetch"], 2);
    assert!(!lock.exists());
    run(&["update"], 0);
    let pinned = fs::read(&lock).unwrap();
    let data: Value = serde_json::from_slice(&pinned).unwrap();
    assert_eq!(data["sources"]["base"]["rev"], rev);
    assert!(data["sources"]["base"]["files"]["src/base/text"].is_string());
    fs::write(base.join("a/extra"), "future").unwrap();
    commit();
    fs::rename(target.join("cache"), root.join("old-cache")).unwrap();
    run(&["plan"], 2);
    run(&["fetch"], 0);
    assert_eq!(fs::read(&lock).unwrap(), pinned);
    fs::rename(&base, root.join("offline")).unwrap();
    run(&["check"], 2);
    let plan = run(&["plan", "--init"], 0);
    assert_eq!(plan, run(&["plan", "--init"], 0));
    assert!(
        plan.contains("-old\n+Run ba./check.")
            && plan
                .contains("base:core:checks, base:ci/b:extra, base:ci/a:extra, addon:tools:tool")
    );
    assert_eq!(fs::read_to_string(&readme).unwrap(), original);
    fs::write(&readme, format!("{original}!")).unwrap();
    apply(&target, &plan, 2);
    assert_eq!(fs::read_to_string(&config).unwrap(), "edited");
    apply(&target, &run(&["plan", "--init"], 0), 0);
    run(&["check"], 0);
    assert_eq!(
        fs::read_to_string(&readme).unwrap(),
        "Title\nBEGIN\nRun ba./check.\nEND\nNotes!"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), body);
    assert_eq!(
        fs::read_to_string(target.join("client/config")).unwrap(),
        "keep"
    );
    assert!(!target.join("local.env").exists());
    fs::remove_file(&config).unwrap();
    apply(&target, &run(&["plan"], 0), 0);
    fs::write(&payload, "unpinned").unwrap();
    run(&["check"], 2);
    assert!(run(&["plan"], 2).contains("digest"));
    fs::write(&payload, body).unwrap();
    for broken in ["BEGIN\n", "BEGIN\nBEGIN\nEND\n"] {
        fs::write(&readme, broken).unwrap();
        run(&["plan"], 2);
    }
    fs::remove_file(&readme).unwrap();
    std::os::unix::fs::symlink(&payload, &readme).unwrap();
    run(&["plan"], 2);
    assert_eq!(fs::read(&lock).unwrap(), pinned);
    fs::rename(root.join("offline"), &base).unwrap();
    let mut broken = private;
    broken["outputs"][0]["extend"] = json!("base:core:checks#missing");
    write(&addon, "module.json", broken);
    run(&["update"], 2);
    assert_eq!(fs::read(&lock).unwrap(), pinned);
}

#[test]
fn maintain_own_workflow() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run = |args: &[&str], code| run(root, args, code);
    let manifest = ".template-engine/manifest.json";
    let exports = ".template-engine/exports.json";
    let module = "templates/check/module.json";
    let file = "templates/check/check.yml";
    let workflow = ".github/workflows/check.yml";
    write(
        root,
        manifest,
        json!({"schema":2,"imports":["self:category"]}),
    );
    write(
        root,
        exports,
        json!({"schema":1,"modules":{"category":"bundle","ci/github":"templates/check"}}),
    );
    write(
        root,
        "bundle/module.json",
        json!({"schema":2,"imports":["self:ci/github"]}),
    );
    let output = json!({"id":"check","file":"check.yml","path":workflow});
    let spec = json!({"schema":2,"outputs":[output]});
    write(root, module, spec.clone());
    fs::write(root.join(file), "- run: template-engine check\n").unwrap();
    run(&["update"], 0);
    assert!(!root.join(".template-engine/lock.json").exists());
    apply(root, &run(&["plan", "--init"], 0), 0);
    run(&["check"], 0);
    fs::write(root.join(file), "- run: nix run . -- check\n").unwrap();
    run(&["check"], 1);
    let plan = run(&["plan"], 0);
    assert!(plan.contains("self:ci/github:check"));
    fs::write(root.join(module), format!("{spec}\n")).unwrap();
    apply(root, &plan, 2);
    apply(root, &run(&["plan"], 0), 0);
    run(&["check"], 0);
    fs::write(root.join(workflow), "edited").unwrap();
    run(&["check"], 1);
    fs::write(root.join(file), "edited").unwrap();
    run(&["check"], 1);
    apply(root, &run(&["plan"], 0), 0);
    run(&["check"], 0);
    for path in [file, module] {
        let mut bad = spec.clone();
        bad["outputs"][0]["path"] = json!(path);
        write(root, module, bad);
        assert!(run(&["plan"], 2).contains("overwrite input"));
    }
    write(
        root,
        module,
        json!({"schema":2,"outputs":[output,{"id":"duplicate","path":workflow,"file":"check.yml"}]}),
    );
    assert!(run(&["plan"], 2).contains("conflicting ownership"));
    for dep in ["self:ci/github", "self:category"] {
        write(root, module, json!({"schema":2,"imports":[dep]}));
        assert!(run(&["plan"], 2).contains(&format!("self:category -> self:ci/github -> {dep}")));
    }
    write(root, module, json!({"schema":2,"imports":["self:secret"]}));
    assert!(run(&["plan"], 2).contains("unknown export"));
    write(
        root,
        exports,
        json!({"schema":1,"modules":{"category":"../escape"}}),
    );
    assert!(run(&["plan"], 2).contains("unsafe path"));
}

#[test]
fn ownership_lifecycle() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run = |args: &[&str], code| run(root, args, code);
    let manifest = ".template-engine/manifest.json";
    let state = root.join(".template-engine/state.json");
    let configure = |outputs: Value| {
        write(
            root,
            "bundle/module.json",
            json!({"schema":2,"outputs":outputs}),
        )
    };
    write(
        root,
        manifest,
        json!({"schema":2,"imports":["self:bundle"]}),
    );
    write(
        root,
        ".template-engine/exports.json",
        json!({"schema":1,"modules":{"bundle":"bundle"}}),
    );
    let first =
        json!({"id":"first","file":"text","path":"notes","region":{"begin":"A","end":"/A"}});
    let second =
        json!({"id":"second","file":"text","path":"notes","region":{"begin":"B","end":"/B"}});
    configure(json!([first,second,{"id":"old","file":"text","path":"old"}]));
    fs::write(root.join("bundle/text"), "managed\n").unwrap();
    let notes = root.join("notes");
    let old = root.join("old");
    fs::write(&notes, "title\nA\n/A\nB\n/B\n").unwrap();
    apply(root, &run(&["plan", "--init"], 0), 0);
    let baseline = fs::read(&state).unwrap();
    configure(json!([second,{"id":"old","file":"text","path":"new"}]));
    run(&["check"], 1);
    let plan = run(&["plan"], 0);
    assert!(
        plan.contains("delete old") && plan.contains("create new") && plan.contains("retire notes")
    );
    fs::write(&old, "changed").unwrap();
    apply(root, &plan, 2);
    assert!(run(&["plan"], 2).contains("modified content"));
    assert!(!root.join("new").exists());
    assert_eq!(fs::read(&state).unwrap(), baseline);
    fs::write(&old, "managed\n").unwrap();
    fs::write(&notes, "custom\nA\nchanged\n/A\nB\nmanaged\n/B\n").unwrap();
    assert!(run(&["plan"], 2).contains("modified content"));
    fs::write(&notes, "custom\nA\nmanaged\n/A\nB\nmanaged\n/B\n").unwrap();
    apply(root, &plan, 2);
    apply(root, &run(&["plan"], 0), 0);
    assert!(!old.exists());
    assert_eq!(
        fs::read_to_string(&notes).unwrap(),
        "custom\nA\n/A\nB\nmanaged\n/B\n"
    );
    configure(json!([second,{"id":"successor","file":"text","path":"new"}]));
    let transfer = run(&["plan"], 0);
    assert!(transfer.contains("successor") && !transfer.contains("delete new"));
    apply(root, &transfer, 0);
    fs::write(root.join("new"), "mine").unwrap();
    write(
        root,
        manifest,
        json!({"schema":2,"imports":[],"exclude":["new"]}),
    );
    let release = run(&["plan"], 0);
    assert!(release.contains("release new"));
    apply(root, &release, 0);
    run(&["check"], 0);
    assert_eq!(fs::read_to_string(root.join("new")).unwrap(), "mine");
    assert_eq!(
        fs::read_to_string(&notes).unwrap(),
        "custom\nA\n/A\nB\n/B\n"
    );
    fs::remove_file(&state).unwrap();
    run(&["check"], 2);
    run(&["plan"], 2);
    fs::write(&state, "{}").unwrap();
    run(&["plan", "--init"], 2);
    run(&["plan"], 2);
}

#[test]
fn resume_after_first_install() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        ".template-engine/manifest.json",
        json!({"schema":2,"imports":["self:sample"]}),
    );
    write(
        root,
        ".template-engine/exports.json",
        json!({"schema":1,"modules":{"sample":"."}}),
    );
    write(
        root,
        "module.json",
        json!({"schema":2,"outputs":[{"id":"one","path":"one","file":"text"},{"id":"two","path":"two","file":"text"}]}),
    );
    fs::write(root.join("text"), "expected").unwrap();
    let plan = run(root, &["plan", "--init"], 0);
    // Fail stdout at the first installation notice, before the state is installed.
    let result = Command::new(env!("CARGO_BIN_EXE_template-engine"))
        .current_dir(root)
        .args(["apply", "--expect", plan.split_whitespace().last().unwrap()])
        .stdout(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(root.join("one").exists() && !root.join("two").exists());
    run(root, &["check"], 2);
    fs::write(root.join("one"), "edited").unwrap();
    assert!(run(root, &["plan"], 2).contains("changed since interruption"));
    fs::write(root.join("one"), "expected").unwrap();
    apply(root, &run(root, &["plan"], 0), 0);
    run(root, &["check"], 0);
}

#[test]
fn conditional_provider_graph() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let repo = root.join("repository");
    let github = root.join("github");
    let target = root.join("project");
    let manifest = ".template-engine/manifest.json";
    let exports = ".template-engine/exports.json";
    let run = |args: &[&str], code| run(&target, args, code);
    let commit = |dir: &Path| {
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["add", "."],
            vec![
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "provider",
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        json!({"git":format!("file://{}", dir.display())})
    };
    write(&github, exports, json!({"schema":1,"modules":{"ci":"."}}));
    write(
        &github,
        "module.json",
        json!({"schema":2,"outputs":[{"id":"workflow","path":"ci.yml","file":"ci","slots":["jobs"]}]}),
    );
    fs::write(github.join("ci"), "jobs:\n{{slot:jobs}}").unwrap();
    let remote = commit(&github);
    write(
        &repo,
        exports,
        json!({"schema":1,"sources":{"actions":remote},"modules":{"default":"."}}),
    );
    write(
        &repo,
        "module.json",
        json!({"schema":2,"provides":["github:actions"],"imports":["actions:ci"]}),
    );
    write(&repo, manifest, json!({"ignored":true}));
    write(&repo, ".template-engine/lock.json", json!({"ignored":true}));
    let baseline = commit(&repo);
    for language in ["rust", "typescript"] {
        let dir = root.join(language);
        write(
            &dir,
            exports,
            json!({"schema":1,"sources":{"ci":remote},"modules":{"default":".","job":"job"}}),
        );
        write(
            &dir,
            "module.json",
            json!({"schema":2,"provides":[language],"imports":[
                {"module":"self:job","when":[language,"github:actions"]},
                {"module":"self:unused","when":["never"]}
            ]}),
        );
        write(
            &dir,
            "job/module.json",
            json!({"schema":2,"imports":["ci:ci"],"provides":["has:job"],
            "outputs":[{"id":"tests","file":"test","extend":"ci:ci:workflow#jobs"}]}),
        );
        fs::write(dir.join("job/test"), format!("  {language}: {{}}\n")).unwrap();
    }
    let mut spec = json!({"schema":2,"sources":{"repository":baseline,"rust":{"path":"../rust"},"ts":{"path":"../typescript"}},
        "imports":["rust:default","ts:default","repository:default",{"module":"self:badge","when":["has:job"]}]});
    write(&target, manifest, spec.clone());
    write(
        &target,
        exports,
        json!({"schema":1,"modules":{"badge":"badge"}}),
    );
    write(
        &target,
        "badge/module.json",
        json!({"schema":2,"outputs":[{"id":"badge","file":"text","path":"badge.md"}]}),
    );
    fs::write(target.join("badge/text"), "tests\n").unwrap();
    run(&["update"], 0);
    let lock = target.join(".template-engine/lock.json");
    let pins: Value = serde_json::from_slice(&fs::read(&lock).unwrap()).unwrap();
    assert_eq!(pins["sources"].as_object().unwrap().len(), 4);
    assert!(pins["sources"]["repository.actions"]["rev"].is_string());
    fs::rename(target.join("cache"), root.join("old-cache")).unwrap();
    run(&["fetch"], 0);
    apply(&target, &run(&["plan", "--init"], 0), 0);
    assert!(target.join("badge.md").is_file());
    let ci = target.join("ci.yml");
    assert_eq!(
        fs::read_to_string(&ci).unwrap(),
        "jobs:\n  rust: {}\n  typescript: {}\n"
    );
    spec["omit"] = json!(["rust:job"]);
    write(&target, manifest, spec.clone());
    run(&["update"], 0);
    apply(&target, &run(&["plan"], 0), 0);
    assert_eq!(
        fs::read_to_string(&ci).unwrap(),
        "jobs:\n  typescript: {}\n"
    );
    spec["omit"] = json!(["repository.actions:ci"]);
    write(&target, manifest, spec.clone());
    run(&["update"], 2);
    spec["omit"] = json!([]);
    spec["sources"]["conflict"] = remote;
    spec["sources"]["conflict"]["ref"] = json!("refs/heads/main");
    spec["imports"] = json!(["repository:default", "conflict:ci"]);
    write(&target, manifest, spec.clone());
    run(&["update"], 2);
    spec["imports"] = json!(["rust:default", "ts:default"]);
    write(&target, manifest, spec);
    fs::rename(&github, root.join("offline")).unwrap();
    run(&["update"], 0);
    let plan = run(&["plan"], 0);
    assert!(plan.contains("delete ci.yml") && plan.contains("delete badge.md"));
    apply(&target, &plan, 0);
    run(&["check"], 0);
}

#[test]
fn encrypted_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let root = dir.join("project");
    let metadata = root.join(".template-engine");
    fs::create_dir_all(&metadata).unwrap();
    let cache = dir.join("cache");
    fs::create_dir(&cache).unwrap();
    let key = dir.join("identity");
    let recipients = dir.join("recipients");
    let generated = Command::new("age-keygen")
        .arg("-o")
        .arg(&key)
        .output()
        .unwrap();
    assert!(generated.status.success());
    let public = Command::new("age-keygen")
        .arg("-y")
        .arg(&key)
        .output()
        .unwrap();
    assert!(public.status.success());
    fs::write(&recipients, public.stdout).unwrap();
    write(
        dir,
        "manifest",
        json!({"schema":2,"imports":["self:private"]}),
    );
    assert!(
        Command::new("age")
            .arg("-R")
            .arg(&recipients)
            .arg("-o")
            .arg(metadata.join("manifest.json.age"))
            .arg(dir.join("manifest"))
            .status()
            .unwrap()
            .success()
    );
    write(
        &root,
        ".template-engine/exports.json",
        json!({"schema":1,"modules":{"private":"."}}),
    );
    write(
        &root,
        "module.json",
        json!({"schema":2,"outputs":[{"id":"hidden","path":"public","file":"payload"}]}),
    );
    fs::write(root.join("payload"), "public text").unwrap();
    let engine = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_template-engine"));
        cmd.current_dir(&root)
            .env("TEMPLATE_ENGINE_IDENTITY", &key)
            .env("TEMPLATE_ENGINE_RECIPIENTS", &recipients)
            .env("XDG_CACHE_HOME", &cache);
        cmd
    };
    let review = |args: &[&str]| {
        let out = engine().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .split_whitespace()
            .last()
            .unwrap()
            .to_owned()
    };
    let id = review(&["plan", "--init"]);
    let apply = ["apply", "--expect", &id];
    assert_eq!(
        engine()
            .args(apply)
            .env_remove("TEMPLATE_ENGINE_RECIPIENTS")
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    assert!(!root.join("public").exists());
    let full = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    assert_eq!(
        engine()
            .args(apply)
            .stdout(full)
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    assert!(root.join("public").exists());
    let journal = metadata.join("pending.json.age");
    assert!(
        fs::read(&journal)
            .unwrap()
            .starts_with(b"age-encryption.org/")
    );
    assert!(!metadata.join("pending.json").exists());
    assert!(
        engine()
            .args(["apply", "--expect", &review(&["plan"])])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!journal.exists());
    assert!(!metadata.join("state.json").exists());
    let state = metadata.join("state.json.age");
    let original = fs::read(&state).unwrap();
    assert!(original.starts_with(b"age-encryption.org/"));
    assert!(engine().arg("check").output().unwrap().status.success());
    assert!(
        engine()
            .args(["apply", "--expect", &review(&["plan"])])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(state).unwrap(), original);
    assert_eq!(
        engine()
            .arg("check")
            .env_remove("TEMPLATE_ENGINE_IDENTITY")
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    fs::write(metadata.join("lock.json"), "{}").unwrap();
    assert_eq!(
        engine().arg("check").output().unwrap().status.code(),
        Some(2)
    );
}

#[test]
fn format_command() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let target = root.join("target");
    let provider = root.join("provider");
    let manifest = |script: &str| {
        write(
            &target,
            ".template-engine/manifest.json",
            json!({"schema":2,"sources":{"local":{"path":"../provider"}},"imports":["local:mod"],
                "format":{"command":["sh","-c",script,"fmt"]}}),
        )
    };
    let trim = r#"sed -i 's/ *$//' "$@""#;
    write(
        &provider,
        ".template-engine/exports.json",
        json!({"schema":1,"modules":{"mod":"."}}),
    );
    write(
        &provider,
        "module.json",
        json!({"schema":2,"outputs":[
            {"id":"all","path":"a.txt","file":"text"},
            {"id":"part","path":"notes.txt","file":"text","region":{"begin":"BEGIN","end":"END"}}
        ]}),
    );
    fs::write(provider.join("text"), "managed  \n").unwrap();
    let (a, notes) = (target.join("a.txt"), target.join("notes.txt"));
    let state = target.join(".template-engine/state.json");
    let lock = target.join(".template-engine/lock.json");
    fs::create_dir_all(&target).unwrap();
    fs::write(&notes, "title\nBEGIN\nEND\ntail\n").unwrap();
    manifest(trim);
    let run = |args: &[&str], code| run(&target, args, code);
    run(&["update"], 0);
    apply(&target, &run(&["plan", "--init"], 0), 0);
    assert_eq!(fs::read_to_string(&a).unwrap(), "managed\n");
    assert_eq!(
        fs::read_to_string(&notes).unwrap(),
        "title\nBEGIN\nmanaged\nEND\ntail\n"
    );
    run(&["check"], 0);

    // Equivalent non-compact metadata survives a no-op apply and update.
    for file in [&state, &lock] {
        let value: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        fs::write(file, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    }
    let metadata = (fs::read(&state).unwrap(), fs::read(&lock).unwrap());
    apply(&target, &run(&["plan"], 0), 0);
    run(&["update"], 0);
    assert_eq!(
        (fs::read(&state).unwrap(), fs::read(&lock).unwrap()),
        metadata
    );

    // Hand-owned text stays free; unformatted managed bytes are drift.
    fs::write(&notes, "mine\nBEGIN\nmanaged\nEND\nmore\n").unwrap();
    run(&["check"], 0);
    fs::write(&a, "managed  \n").unwrap();
    run(&["check"], 1);
    fs::write(&a, "managed\n").unwrap();
    run(&["check"], 0);

    // Failing formatters leave the project untouched.
    fs::write(provider.join("text"), "next  \n").unwrap();
    run(&["update"], 0);
    let metadata = (fs::read(&state).unwrap(), fs::read(&lock).unwrap());
    let reviewed = run(&["plan"], 0);
    let files = |dir: &Path| {
        let mut all = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        all.sort();
        all
    };
    let before = (files(&target), files(&target.join(".template-engine")));
    for (script, reason) in [
        (r#"sed -i 's/$/!/' "$@""#, "did not converge"),
        ("touch extra", "unexpected formatter output"),
        (
            r#"if test -f .template-engine/state.json; then sed -i 's/"schema": 1/"schema": 2/' .template-engine/state.json; fi"#,
            "changed metadata",
        ),
        (r#"sed -i 's/^mine$/yours/' "$@""#, "unowned content"),
        (r#"sed -i '/^BEGIN$/d' "$@""#, "missing marker"),
        ("exit 1", "format failed"),
    ] {
        manifest(script);
        assert!(run(&["plan"], 2).contains(reason));
        apply(&target, &reviewed, 2);
        assert_eq!(fs::read_to_string(&a).unwrap(), "managed\n");
        assert_eq!(
            fs::read_to_string(&notes).unwrap(),
            "mine\nBEGIN\nmanaged\nEND\nmore\n"
        );
        assert_eq!(
            (fs::read(&state).unwrap(), fs::read(&lock).unwrap()),
            metadata
        );
        assert_eq!(
            (files(&target), files(&target.join(".template-engine"))),
            before
        );
    }
    manifest(trim);
    apply(&target, &run(&["plan"], 0), 0);
    assert_eq!(fs::read_to_string(&a).unwrap(), "next\n");
    run(&["check"], 0);
}
