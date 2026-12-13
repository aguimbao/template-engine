use crate::{
    graph::{Resolution, valid},
    safe,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub id: String,
    pub file: String,
    path: Option<String>,
    region: Option<Region>,
    pub replace: Option<String>,
    pub extend: Option<String>,
    #[serde(default)]
    slots: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Region {
    begin: String,
    end: String,
}

pub struct Claim {
    pub origins: Vec<String>,
    path: String,
    pub region: Option<Region>,
    pub bytes: Vec<u8>,
    slots: BTreeMap<String, Vec<u8>>,
}

pub type Groups = BTreeMap<String, Vec<Claim>>;

pub fn excluded(path: &str, exclude: &[String]) -> bool {
    exclude
        .iter()
        .any(|e| e == path || (e.ends_with('/') && path.starts_with(e)))
}

impl Resolution {
    pub fn compose(&mut self, exclude: &[String], review: bool) -> Result<Groups> {
        let mut ids = BTreeSet::new();
        let mut claims = BTreeMap::<String, Claim>::new();
        for (name, output, bytes) in self.outputs.drain(..) {
            let id = format!("{name}:{}", output.id);
            ensure!(
                valid(&output.id) && ids.insert(id.clone()),
                "invalid or duplicate {id}"
            );
            match (output.path, output.replace, output.extend) {
                (Some(path), None, None) => {
                    safe(&path)?;
                    let mut slots = BTreeMap::new();
                    for slot in output.slots {
                        ensure!(
                            valid(&slot) && slots.insert(slot, vec![]).is_none(),
                            "invalid or duplicate slot in {id}"
                        );
                    }
                    claims.insert(
                        id.clone(),
                        Claim {
                            origins: vec![id],
                            path,
                            region: output.region,
                            bytes,
                            slots,
                        },
                    );
                }
                (None, Some(target), None) => {
                    let claim = claims
                        .get_mut(&target)
                        .context("unknown replacement target")?;
                    ensure!(
                        output.region.is_none()
                            && output.slots.is_empty()
                            && claim.origins.len() == 1,
                        "ambiguous replacement: {target}"
                    );
                    claim.bytes = bytes;
                    claim.slots.clear();
                    claim.origins.push(id);
                }
                (None, None, Some(target)) => {
                    ensure!(
                        output.region.is_none() && output.slots.is_empty(),
                        "invalid extension: {id}"
                    );
                    let (key, slot) = target
                        .split_once('#')
                        .context("expected source:export:id#slot")?;
                    let claim = claims.get_mut(key).context("unknown extension target")?;
                    claim
                        .slots
                        .get_mut(slot)
                        .context("unknown slot")?
                        .extend(bytes);
                    claim.origins.push(id);
                }
                _ => anyhow::bail!("{id}: choose exactly one of path, replace, extend"),
            }
        }
        let mut groups = Groups::new();
        for (_, mut claim) in claims {
            let path = &claim.path;
            if excluded(path, exclude) {
                if review {
                    println!("excluded {path}");
                }
                continue;
            }
            ensure!(
                !self.local_files.contains(path),
                "output would overwrite input: {path}"
            );
            if !claim.slots.is_empty() {
                let template = std::str::from_utf8(&claim.bytes)?;
                let mut edits = Vec::new();
                for (slot, content) in &claim.slots {
                    let token = format!("{{{{slot:{slot}}}}}");
                    let mut matches = template.match_indices(&token);
                    let (at, _) = matches.next().context("missing slot marker")?;
                    ensure!(matches.next().is_none(), "duplicate slot: {slot}");
                    edits.push((at, at + token.len(), content.as_slice()));
                }
                splice(&mut claim.bytes, edits)?;
            }
            groups.entry(path.clone()).or_default().push(claim);
        }
        Ok(groups)
    }
}

fn splice(bytes: &mut Vec<u8>, mut edits: Vec<(usize, usize, &[u8])>) -> Result<()> {
    edits.sort_by_key(|e| e.0);
    let mut limit = bytes.len() + 1;
    for (start, end, data) in edits.into_iter().rev() {
        ensure!(end <= limit && start <= end, "overlapping edits");
        bytes.splice(start..end, data.iter().copied());
        limit = start;
    }
    Ok(())
}

impl Region {
    pub fn bounds(&self, bytes: &[u8]) -> Result<(usize, usize, usize, usize)> {
        let find = |marker: &str| -> Result<(usize, usize)> {
            ensure!(
                !marker.is_empty() && !marker.contains(['\n', '\r']),
                "invalid marker"
            );
            let mut found = None;
            let mut offset = 0;
            for line in bytes.split_inclusive(|c| *c == b'\n') {
                let text = line.strip_suffix(b"\n").unwrap_or(line);
                if text.strip_suffix(b"\r").unwrap_or(text) == marker.as_bytes() {
                    ensure!(found.is_none(), "duplicate marker: {marker}");
                    found = Some((offset, offset + line.len()));
                }
                offset += line.len();
            }
            found.context(format!("missing marker: {marker}"))
        };
        let (a, b) = find(&self.begin)?;
        let (c, d) = find(&self.end)?;
        ensure!(b <= c, "invalid marker order");
        Ok((a, b, c, d))
    }
}

pub fn render(before: Option<&[u8]>, claims: &[Claim], retired: &[&Region]) -> Result<Vec<u8>> {
    if claims.iter().any(|c| c.region.is_none()) {
        ensure!(
            claims.len() == 1 && retired.is_empty(),
            "conflicting ownership"
        );
        return Ok(claims[0].bytes.clone());
    }
    let mut bytes = before.context("missing region target")?.to_vec();
    let mut spans = Vec::new();
    let mut edits = Vec::new();
    for region in retired {
        let (a, b, c, d) = region.bounds(&bytes)?;
        spans.push((a, d));
        edits.push((b, c, &[][..]));
    }
    for claim in claims {
        let (a, b, c, d) = claim.region.as_ref().unwrap().bounds(&bytes)?;
        ensure!(
            claim.bytes.is_empty() || claim.bytes.ends_with(b"\n"),
            "region needs final newline"
        );
        spans.push((a, d));
        edits.push((b, c, claim.bytes.as_slice()));
    }
    spans.sort_unstable();
    ensure!(
        spans.windows(2).all(|w| w[0].1 <= w[1].0),
        "overlapping regions"
    );
    splice(&mut bytes, edits)?;
    for claim in claims {
        claim.region.as_ref().unwrap().bounds(&bytes)?;
    }
    Ok(bytes)
}
