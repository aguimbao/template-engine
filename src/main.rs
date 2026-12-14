mod composition;
mod format;
mod graph;
mod source;
mod state;
mod storage;
use storage::Storage;

use anyhow::{Context, Result, ensure};
use graph::Manifest;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::ExitCode,
};

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn safe(path: &str) -> Result<()> {
    safe_input(path)?;
    ensure!(
        !path.split('/').any(|p| p == ".template-engine"),
        "reserved output path: {path}"
    );
    Ok(())
}

fn safe_input(path: &str) -> Result<()> {
    ensure!(
        !path.contains('\\')
            && !path.chars().any(char::is_control)
            && path
                .split('/')
                .all(|s| !matches!(s, "" | "." | ".." | ".git" | ".hg" | ".svn" | ".jj")),
        "unsafe path: {path:?}"
    );
    Ok(())
}

fn read(root: &Path, file: &str) -> Result<Option<Vec<u8>>> {
    let mut path = root.to_path_buf();
    let mut parts = file.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            if parts.peek().is_some() {
                meta.is_dir()
            } else {
                meta.is_file()
            },
            "unsafe file or directory: {}",
            path.display()
        );
    }
    Ok(Some(fs::read(path)?))
}

struct Change {
    path: String,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
    mode: Option<u32>,
    sources: Vec<String>,
}

impl Change {
    fn show(&self) {
        let operation = if self.after.is_none() {
            "delete"
        } else if self.before.is_some() {
            "update"
        } else {
            "create"
        };
        println!("{operation} {} <- {}", self.path, self.sources.join(", "));
        let old = self.before.as_deref().unwrap_or_default();
        let new = self.after.as_deref().unwrap_or_default();
        let text = |b: &[u8]| {
            !b.iter()
                .any(|c| c.is_ascii_control() && !matches!(c, b'\r' | b'\n' | b'\t'))
        };
        if let (Ok(a), Ok(b)) = (std::str::from_utf8(old), std::str::from_utf8(new))
            && text(old)
            && text(new)
        {
            let label = if self.before.is_none() {
                "/dev/null".to_owned()
            } else {
                format!("a/{}", self.path)
            };
            let dest = if self.after.is_none() {
                "/dev/null".to_owned()
            } else {
                format!("b/{}", self.path)
            };
            print!(
                "{}",
                similar::TextDiff::from_lines(a, b)
                    .unified_diff()
                    .header(&label, &dest)
            );
        } else {
            println!(
                "sha256: {} -> {}",
                self.before
                    .as_deref()
                    .map(digest)
                    .unwrap_or_else(|| "absent".into()),
                self.after
                    .as_deref()
                    .map(digest)
                    .unwrap_or_else(|| "absent".into())
            );
        }
    }
}

fn install(store: Storage, changes: &[Change], pending: &[u8], recovering: bool) -> Result<()> {
    let mut staged = Vec::new();
    for change in changes {
        let Some(after) = &change.after else {
            staged.push((change, None));
            continue;
        };
        let parent = Path::new(&change.path).parent().unwrap();
        let parent = Path::new(".").join(parent);
        fs::create_dir_all(&parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&store.encode(&change.path, after)?)?;
        if let Some(mode) = change.mode {
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
        }
        staged.push((change, Some(file)));
    }
    if !recovering && changes.is_empty() {
        return Ok(());
    }
    if !recovering {
        let mut marker = tempfile::NamedTempFile::new_in(".template-engine")?;
        marker.write_all(&store.encode(state::PENDING, pending)?)?;
        marker.persist_noclobber(store.path(state::PENDING))?;
    }
    for (change, file) in staged {
        ensure!(
            store.read(&change.path)? == change.before,
            "changed during apply: {}",
            change.path
        );
        let path = store.path(&change.path);
        let Some(file) = file else {
            fs::remove_file(&path)?;
            continue;
        };
        if change.before.is_none() {
            file.persist_noclobber(&path)?;
        } else {
            file.persist(&path)?;
        }
        writeln!(std::io::stdout(), "installed change")?;
    }
    fs::remove_file(store.path(state::PENDING))?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let command = match args.as_slice() {
        [cmd] if matches!(cmd.as_str(), "update" | "fetch" | "check" | "plan") => cmd.as_str(),
        [cmd, flag] if cmd == "plan" && flag == "--init" => "plan",
        [cmd, flag, _] if cmd == "apply" && flag == "--expect" => "apply",
        _ => {
            eprintln!(
                "usage: template-engine update | fetch | check | plan [--init] | apply --expect REVIEW_ID"
            );
            return ExitCode::from(2);
        }
    };
    if command != "plan" {
        std::panic::set_hook(Box::new(|_| eprintln!("error: internal failure")));
    }
    match run(command, &args) {
        Ok(status) => ExitCode::from(status),
        Err(err) => {
            if command == "plan" {
                eprintln!("error: {err:#}");
            } else {
                let hint = match command {
                    "update" | "fetch" => "verify inputs and access",
                    "apply" => "check for interruption and review again",
                    _ => "verify inputs and ownership",
                };
                eprintln!("error: {command} failed; {hint}; run plan privately for details");
            }
            ExitCode::from(2)
        }
    }
}

fn run(command: &str, args: &[String]) -> Result<u8> {
    let review = command == "plan";
    let guard = fs::File::open(".template-engine").context("no .template-engine directory here")?;
    if matches!(command, "apply" | "update") {
        guard.try_lock().context("project busy; retry")?;
    } else {
        guard.try_lock_shared().context("project busy; retry")?;
    }
    let store = Storage::detect()?;
    let pending = store.read(state::PENDING)?;
    if pending.is_some() {
        ensure!(
            matches!(command, "fetch" | "plan" | "apply"),
            "interrupted apply; run plan to recover"
        );
        if review {
            println!("recover interrupted apply");
        }
    }
    let raw = store
        .read(storage::MANIFEST)?
        .context("no .template-engine/manifest.json here")?;
    let spec: Manifest = serde_json::from_slice(&raw)?;
    let mut resolved = spec.resolve(command, store)?;
    let groups = resolved.compose(&spec.exclude, review)?;
    if command == "update" {
        resolved.lock.save(store, spec.format.as_ref())?;
        println!("dependencies resolved");
        return Ok(0);
    }
    if command == "fetch" {
        println!("dependencies verified");
        return Ok(0);
    }
    let init = args.get(1).is_some_and(|s| s == "--init")
        || args.get(2).is_some_and(|s| s.starts_with("init-"));
    let inputs = digest(&serde_json::to_vec(&(
        store.path(storage::MANIFEST),
        digest(&raw),
        &resolved.fingerprint,
    ))?);
    let recovery = pending
        .as_deref()
        .map(|bytes| state::Recovery::load(store, bytes, &inputs))
        .transpose()?;
    let (changes, states) = state::plan(
        store,
        &groups,
        &spec,
        &resolved.local_files,
        init,
        recovery.as_ref(),
        review,
    )?;
    let id = digest(&serde_json::to_vec(&(
        env::current_dir()?,
        &inputs,
        pending.as_deref().map(digest),
        states,
    ))?);
    let id = if init { format!("init-{id}") } else { id };
    if command == "apply" {
        ensure!(args[2] == id, "stale review ID; run plan again");
        let marker = state::Recovery::encode(inputs, &changes)?;
        install(store, &changes, &marker, pending.is_some())?;
        println!("apply complete");
    } else if review {
        for change in &changes {
            change.show();
            for id in &change.sources {
                if let Some(location) = resolved.locations.get(id) {
                    println!("  source {id} = {location}");
                }
            }
        }
        println!("review {id}");
    } else if changes.is_empty() {
        println!("compliant");
    } else {
        println!("drift detected; run plan privately for details");
        return Ok(1);
    }
    Ok(0)
}
