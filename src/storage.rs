use crate::{
    read,
    source::LOCK,
    state::{FILE, PENDING},
};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

pub const MANIFEST: &str = ".template-engine/manifest.json";

#[derive(Clone, Copy, PartialEq)]
pub enum Storage {
    Plain,
    Age,
}

impl Storage {
    pub fn detect() -> Result<Self> {
        let encrypted = Path::new(&Self::Age.path(MANIFEST)).try_exists()?;
        let (mode, other) = if encrypted {
            (Self::Age, Self::Plain)
        } else {
            (Self::Plain, Self::Age)
        };
        for path in [MANIFEST, LOCK, FILE, PENDING] {
            match std::fs::symlink_metadata(other.path(path)) {
                Ok(_) => anyhow::bail!("mixed plaintext and age metadata"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(mode)
    }

    pub fn path(self, logical: &str) -> String {
        if self == Self::Age && matches!(logical, MANIFEST | LOCK | FILE | PENDING) {
            format!("{logical}.age")
        } else {
            logical.into()
        }
    }

    pub fn read(self, logical: &str) -> Result<Option<Vec<u8>>> {
        let path = self.path(logical);
        let bytes = read(Path::new("."), &path)?;
        if path == logical {
            return Ok(bytes);
        }
        bytes.map(|data| age(false, &data)).transpose()
    }

    pub fn encode(self, logical: &str, data: &[u8]) -> Result<Vec<u8>> {
        if self.path(logical) == logical {
            return Ok(data.to_vec());
        }
        let ciphertext = age(true, data)?;
        ensure!(
            age(false, &ciphertext)? == data,
            "cannot read back encrypted metadata"
        );
        Ok(ciphertext)
    }
}

fn age(encrypt: bool, data: &[u8]) -> Result<Vec<u8>> {
    let (args, var) = if encrypt {
        (["--encrypt", "-R"], "TEMPLATE_ENGINE_RECIPIENTS")
    } else {
        (["--decrypt", "-i"], "TEMPLATE_ENGINE_IDENTITY")
    };
    let path = PathBuf::from(env::var_os(var).context(var)?);
    ensure!(path.is_absolute(), "expected absolute path in {var}");
    let mut child = Command::new("age")
        .args(args)
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start age")?;
    let mut input = child.stdin.take().context("age stdin")?;
    // Drain output concurrently: either side may exceed the pipe buffer.
    thread::scope(|scope| {
        let writer = scope.spawn(move || input.write_all(data));
        let output = child.wait_with_output()?;
        let written = writer
            .join()
            .map_err(|_| anyhow::anyhow!("age input failed"))?;
        ensure!(
            output.status.success(),
            "age {} failed; verify {var} and input",
            args[0]
        );
        written?;
        Ok(output.stdout)
    })
}
