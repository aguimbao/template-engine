use crate::{
    Change,
    composition::{self, Claim, Groups, Region},
    digest,
    format::{self, Files},
    graph::Manifest,
    read, safe,
    storage::Storage,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
};

pub const FILE: &str = ".template-engine/state.json";
pub const PENDING: &str = ".template-engine/pending.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    inputs: String,
    targets: BTreeMap<String, [Option<String>; 2]>,
}

impl Recovery {
    pub fn encode(inputs: String, changes: &[Change]) -> Result<Vec<u8>> {
        let targets = changes
            .iter()
            .map(|change| {
                (
                    change.path.clone(),
                    [
                        change.before.as_deref().map(digest),
                        change.after.as_deref().map(digest),
                    ],
                )
            })
            .collect();
        Ok(serde_json::to_vec(&Self { inputs, targets })?)
    }

    pub fn load(store: Storage, data: &[u8], inputs: &str) -> Result<Self> {
        let recovery: Self = serde_json::from_slice(data).context(PENDING)?;
        ensure!(
            recovery.inputs == inputs,
            "restore interrupted apply's original inputs first"
        );
        for (path, hashes) in &recovery.targets {
            if path != FILE {
                safe(path)?;
            }
            let current = store.read(path)?.as_deref().map(digest);
            ensure!(
                hashes.contains(&current),
                "changed since interruption: {path}; restore before retrying"
            );
        }
        Ok(recovery)
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct State {
    schema: u8,
    files: BTreeMap<String, Vec<Owner>>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Owner {
    origins: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    region: Option<Region>,
    sha256: String,
}

fn owned<'a>(bytes: &'a [u8], region: &Option<Region>) -> Result<&'a [u8]> {
    if let Some(region) = region {
        let (_, start, end, _) = region.bounds(bytes)?;
        Ok(&bytes[start..end])
    } else {
        Ok(bytes)
    }
}

fn reconcile(
    before: Option<&[u8]>,
    previous: &[Owner],
    claims: &[Claim],
) -> Result<Option<Vec<u8>>> {
    let mut retired = Vec::new();
    for old in previous {
        if claims.iter().any(|c| c.region == old.region) {
            continue;
        }
        let Some(bytes) = before else { continue };
        ensure!(
            digest(owned(bytes, &old.region)?) == old.sha256,
            "modified content losing ownership ({}); restore it or exclude the path to keep it",
            old.origins.join(", ")
        );
        if let Some(region) = &old.region {
            retired.push(region);
        } else {
            ensure!(
                claims.is_empty(),
                "release whole-file ownership before adopting regions"
            );
        }
    }
    if claims.is_empty() && retired.is_empty() {
        return Ok(None);
    }
    Ok(Some(composition::render(before, claims, &retired)?))
}

pub fn plan(
    store: Storage,
    groups: &Groups,
    spec: &Manifest,
    inputs: &BTreeSet<String>,
    init: bool,
    recovery: Option<&Recovery>,
    review: bool,
) -> Result<(Vec<Change>, String)> {
    let root = Path::new(".");
    let raw = store.read(FILE)?;
    let prior = if let Some(data) = &raw {
        ensure!(!init, "{FILE} already exists; use plan");
        let state: State = serde_json::from_slice(data).context(FILE)?;
        ensure!(state.schema == 1, "unsupported ownership schema");
        state.files
    } else {
        ensure!(
            init || recovery.is_some_and(|r| r.targets.get(FILE).is_some_and(|t| t[0].is_none())),
            "missing {FILE}; restore it, or use plan --init for first adoption only"
        );
        BTreeMap::new()
    };
    let mut next = State {
        schema: 1,
        files: BTreeMap::new(),
    };
    let mut candidates = Vec::new();
    let mut formatted = Files::new();
    let mut changes = Vec::new();
    let mut snapshots = Vec::new();
    let paths: BTreeSet<_> = prior.keys().chain(groups.keys()).collect();
    for path in paths {
        safe(path)?;
        let previous = prior.get(path).map(Vec::as_slice).unwrap_or_default();
        let claims = groups.get(path).map(Vec::as_slice).unwrap_or_default();
        if prior.contains_key(path) {
            let mut regions = BTreeSet::new();
            ensure!(
                !previous.is_empty()
                    && previous.iter().all(|owner| {
                        !owner.origins.is_empty()
                            && owner.sha256.len() == 64
                            && owner.sha256.bytes().all(|c| c.is_ascii_hexdigit())
                            && (owner.region.is_some() || previous.len() == 1)
                            && regions.insert(&owner.region)
                    }),
                "invalid ownership record: {path}"
            );
        }
        if composition::excluded(path, &spec.exclude) {
            if review {
                println!("release {path} (excluded; keep contents)");
            }
            continue;
        }
        ensure!(
            !inputs.contains(path),
            "previous output is now an input: {path}; exclude to release"
        );
        ensure!(
            !Path::new(path)
                .ancestors()
                .skip(1)
                .any(|p| groups.contains_key(p.to_str().unwrap())),
            "file/directory conflict: {path}"
        );
        let before = read(root, path)?;
        let mode = before
            .as_ref()
            .map(|_| fs::symlink_metadata(path).map(|m| m.permissions().mode()))
            .transpose()?;
        let completed = recovery
            .and_then(|r| r.targets.get(path))
            .is_some_and(|t| before.as_deref().map(digest) == t[1]);
        let after = if completed && claims.is_empty() {
            before.clone()
        } else if completed {
            Some(composition::render(before.as_deref(), claims, &[])?)
        } else {
            reconcile(before.as_deref(), previous, claims).with_context(|| path.clone())?
        };
        ensure!(
            !claims.is_empty()
                || !spec
                    .format
                    .as_ref()
                    .is_some_and(|f| f.inputs.contains(path)),
            "cannot retire an active formatter input: {path}"
        );
        if spec.format.is_some() && !claims.is_empty() {
            formatted.insert(
                path.clone(),
                after.clone().context("missing rendered output")?,
            );
        }
        candidates.push((path, before, after, mode, claims, previous, completed));
    }
    if let Some(format) = &spec.format {
        format.run(&mut formatted, &Files::new())?;
    }
    for (path, before, mut after, mode, claims, previous, completed) in candidates {
        if let Some(result) = formatted.get(path) {
            // Restoring the original region bodies must restore the entire candidate.
            ensure!(
                Some(composition::render(Some(result), claims, &[])?) == after,
                "formatter modified unowned content: {path}"
            );
            after = Some(result.clone());
        }
        snapshots.push((
            path,
            mode,
            before.as_deref().map(digest),
            after.as_deref().map(digest),
        ));
        if !claims.is_empty() {
            let bytes = after.as_deref().context("missing rendered output")?;
            let mut owners = Vec::new();
            for claim in claims {
                let sha256 = digest(owned(bytes, &claim.region)?);
                if !completed
                    && let Some(data) = &before
                    && let Some(old) = previous
                        .iter()
                        .find(|o| o.region == claim.region && o.origins != claim.origins)
                {
                    let current = digest(owned(data, &old.region)?);
                    ensure!(
                        current == old.sha256 || current == sha256,
                        "modified content losing ownership: {path}"
                    );
                }
                owners.push(Owner {
                    origins: claim.origins.clone(),
                    region: claim.region.clone(),
                    sha256,
                });
            }
            next.files.insert(path.clone(), owners);
        }
        let mut sources: Vec<_> = claims.iter().flat_map(|c| c.origins.clone()).collect();
        for old in previous {
            if !claims
                .iter()
                .any(|c| c.region == old.region && c.origins == old.origins)
            {
                if review {
                    println!("retire {path} <- {}", old.origins.join(", "));
                }
                sources.extend(old.origins.iter().map(|id| format!("previously {id}")));
            }
        }
        if before != after {
            changes.push(Change {
                path: path.clone(),
                before,
                after,
                mode,
                sources,
            });
        }
    }
    let data = match &raw {
        Some(data) if prior == next.files => data.clone(),
        _ => format::metadata(store, spec.format.as_ref(), FILE, &next, &formatted)?,
    };
    let fingerprint = digest(&serde_json::to_vec(&(
        snapshots,
        raw.as_deref().map(digest),
        digest(&data),
    ))?);
    if raw.as_ref() != Some(&data) {
        changes.push(Change {
            path: FILE.into(),
            before: raw,
            after: Some(data),
            mode: None,
            sources: vec!["ownership".into()],
        });
    }
    if let Some(recovery) = recovery {
        for change in &changes {
            ensure!(
                recovery
                    .targets
                    .get(&change.path)
                    .is_some_and(|t| t[1] == change.after.as_deref().map(digest)),
                "recovery plan diverged: {}",
                change.path
            );
        }
    }
    Ok((changes, fingerprint))
}
