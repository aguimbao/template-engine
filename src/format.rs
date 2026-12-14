use crate::{read, safe, storage::Storage};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Format {
    command: Vec<String>,
    #[serde(default)]
    pub inputs: BTreeSet<String>,
}

pub type Files = BTreeMap<String, Vec<u8>>;

impl Format {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.command.first().is_some_and(|s| !s.is_empty()),
            "empty format command"
        );
        for path in &self.inputs {
            safe(path)?;
        }
        Ok(())
    }

    pub fn run(&self, files: &mut Files, context: &Files) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let mut inputs = Files::new();
        for path in &self.inputs {
            if !files.contains_key(path) {
                let bytes = match context.get(path) {
                    Some(data) => data.clone(),
                    None => read(Path::new("."), path)?
                        .with_context(|| format!("missing format input: {path}"))?,
                };
                inputs.insert(path.clone(), bytes);
            }
        }
        let mut allowed = BTreeSet::new();
        for (path, data) in files.iter().chain(&inputs) {
            let dest = root.join(path);
            allowed.extend(
                dest.ancestors()
                    .take_while(|p| *p != root)
                    .map(Path::to_owned),
            );
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::write(dest, data)?;
        }
        let mut command = Command::new(&self.command[0]);
        command
            .args(&self.command[1..])
            .args(files.keys().map(|path| format!("./{path}")))
            .current_dir(root)
            .env_clear()
            .env("PATH", env::var_os("PATH").context("missing PATH")?);
        for pass in 1..=2 {
            let output = command.output().context("start format command")?;
            ensure!(
                output.status.success(),
                "format failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            check_tree(root, &allowed)?;
            for (path, data) in &inputs {
                ensure!(
                    read(root, path)?.as_ref() == Some(data),
                    "formatter changed input: {path}"
                );
            }
            for (path, data) in files.iter_mut() {
                let result =
                    read(root, path)?.with_context(|| format!("formatter removed {path}"))?;
                ensure!(
                    pass == 1 || result == *data,
                    "format did not converge: {path}"
                );
                *data = result;
            }
        }
        Ok(())
    }
}

fn check_tree(dir: &Path, allowed: &BTreeSet<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        ensure!(
            allowed.contains(&path),
            "unexpected formatter output: {}",
            path.display()
        );
        let meta = path.symlink_metadata()?;
        if meta.is_dir() {
            check_tree(&path, allowed)?;
        } else {
            ensure!(
                meta.is_file() && meta.nlink() == 1,
                "unsafe formatter output"
            );
        }
    }
    Ok(())
}

pub fn metadata<T: Serialize + DeserializeOwned + PartialEq>(
    store: Storage,
    format: Option<&Format>,
    path: &str,
    value: &T,
    context: &Files,
) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    // Never materialize decrypted metadata for an external tool.
    if store == Storage::Plain
        && let Some(format) = format
    {
        let mut files = Files::from([(path.to_owned(), bytes)]);
        format.run(&mut files, context)?;
        bytes = files.remove(path).unwrap();
        ensure!(
            serde_json::from_slice::<T>(&bytes).context("invalid formatted JSON")? == *value,
            "formatter changed metadata: {path}"
        );
    }
    Ok(bytes)
}
