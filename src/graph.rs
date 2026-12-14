use crate::{
    composition::Output,
    digest, safe,
    source::{Input, Lock, Source},
    storage::Storage,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::Path,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    schema: u8,
    #[serde(default)]
    sources: BTreeMap<String, Input>,
    imports: Vec<Import>,
    #[serde(default)]
    omit: BTreeSet<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub format: Option<crate::format::Format>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exports {
    schema: u8,
    #[serde(default)]
    sources: BTreeMap<String, Input>,
    modules: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Module {
    schema: u8,
    #[serde(default)]
    imports: Vec<Import>,
    #[serde(default)]
    provides: Vec<String>,
    #[serde(default)]
    outputs: Vec<Output>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Import {
    Required(String),
    Optional { module: String, when: Vec<String> },
}

fn capability(name: &str) -> bool {
    name.split(':').all(valid)
}

struct Repository {
    source: Source,
    exports: Exports,
    files: BTreeMap<String, String>,
}

impl Repository {
    fn open(source: Source) -> Result<Self> {
        let path = ".template-engine/exports.json";
        let data = source.read(path)?;
        let exports: Exports = serde_json::from_slice(&data).context(path)?;
        ensure!(exports.schema == 1, "unsupported exports schema");
        validate_sources(&exports.sources)?;
        for (name, dir) in &exports.modules {
            ensure!(name.split('/').all(valid), "invalid export name: {name}");
            if dir != "." {
                crate::safe_input(dir)?;
            }
        }
        Ok(Self {
            source,
            exports,
            files: BTreeMap::from([(path.into(), digest(&data))]),
        })
    }

    fn read(&mut self, dir: &str, file: &str) -> Result<Vec<u8>> {
        crate::safe_input(file)?;
        let path = if dir == "." {
            file.to_owned()
        } else {
            format!("{dir}/{file}")
        };
        let bytes = self.source.read(&path)?;
        self.files.insert(path, digest(&bytes));
        Ok(bytes)
    }
}

pub fn valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
}

fn validate_sources(sources: &BTreeMap<String, Input>) -> Result<()> {
    for alias in sources.keys() {
        ensure!(
            valid(alias) && alias != "self",
            "invalid source alias: {alias}"
        );
    }
    Ok(())
}

struct Graph<'a> {
    manifest: &'a Manifest,
    locked: &'a Lock,
    command: &'a str,
    repos: BTreeMap<String, Repository>,
    inputs: BTreeMap<String, Input>,
    bindings: BTreeMap<(String, String), String>,
    modules: BTreeMap<String, (String, Module)>,
    stack: Vec<String>,
    seen: BTreeSet<String>,
    order: Vec<String>,
    enabled: BTreeSet<String>,
    omitted: BTreeSet<String>,
}

impl Graph<'_> {
    fn bind(&mut self, parent: &str, alias: &str) -> Result<String> {
        if alias == "self" {
            let key = if parent.is_empty() { "self" } else { parent };
            if !self.repos.contains_key(key) {
                self.repos.insert(
                    key.into(),
                    Repository::open(Source::Local(env::current_dir()?))?,
                );
            }
            return Ok(key.into());
        }
        let binding = (parent.to_owned(), alias.to_owned());
        if let Some(key) = self.bindings.get(&binding) {
            return Ok(key.clone());
        }
        let (key, sources, root) = if parent.is_empty() {
            (
                alias.to_owned(),
                &self.manifest.sources,
                Some(Path::new(".")),
            )
        } else {
            let repo = &self.repos[parent];
            let root = match &repo.source {
                Source::Local(root) => Some(root.as_path()),
                Source::Git(..) => None,
            };
            (format!("{parent}.{alias}"), &repo.exports.sources, root)
        };
        let input = sources
            .get(alias)
            .with_context(|| format!("unknown source: {key}"))?;
        let existing = match input {
            Input::Local { .. } => {
                let root =
                    input.local_root(root.context("Git providers cannot import local paths")?)?;
                if root == env::current_dir()? {
                    ensure!(!parent.is_empty(), "use self for the current checkout");
                    return self.bind("", "self");
                }
                self.repos.iter().find_map(|(name, repo)| {
                    matches!(&repo.source, Source::Local(path) if path == &root).then_some(name)
                })
            }
            Input::Git { git, reference } => {
                if git.starts_with("file:")
                    && let Some(Input::Git { git: origin, .. }) = self.inputs.get(parent)
                {
                    ensure!(
                        origin.starts_with("file:"),
                        "remote providers cannot import file URLs"
                    );
                }
                let mut found = None;
                for (name, other) in &self.inputs {
                    if let Input::Git {
                        git: url,
                        reference: selector,
                    } = other
                        && git == url
                    {
                        ensure!(
                            reference.as_deref().unwrap_or("HEAD")
                                == selector.as_deref().unwrap_or("HEAD"),
                            "conflicting Git selectors: {name} and {key}"
                        );
                        found = Some(name);
                        break;
                    }
                }
                found
            }
        };
        let key = if let Some(name) = existing {
            name.clone()
        } else {
            let source = input
                .open(
                    root.unwrap_or(Path::new(".")),
                    self.locked.sources.get(&key),
                    self.command,
                )
                .with_context(|| key.clone())?;
            self.inputs.insert(key.clone(), input.clone());
            self.repos.insert(
                key.clone(),
                Repository::open(source).with_context(|| key.clone())?,
            );
            key
        };
        self.bindings.insert(binding, key.clone());
        Ok(key)
    }

    fn qualify(&mut self, parent: &str, reference: &str) -> Result<String> {
        let (alias, rest) = reference
            .split_once(':')
            .context("expected source:export")?;
        let key = self.bind(parent, alias)?;
        Ok(format!("{key}:{rest}"))
    }

    fn visit(&mut self, parent: &str, import: &Import) -> Result<()> {
        let (reference, when) = match import {
            Import::Required(name) => (name, None),
            Import::Optional { module, when } => {
                ensure!(
                    !when.is_empty() && when.iter().all(|cap| capability(cap)),
                    "invalid condition: {module}"
                );
                (module, Some(when))
            }
        };
        let (binding, export) = reference
            .split_once(':')
            .context("expected source:export")?;
        ensure!(
            valid(binding) && export.split('/').all(valid),
            "invalid import: {reference}"
        );
        let declared = if parent.is_empty() {
            reference.clone()
        } else if binding == "self" {
            format!("{parent}:{export}")
        } else {
            format!("{parent}.{reference}")
        };
        if self.manifest.omit.contains(&declared) {
            ensure!(when.is_some(), "cannot omit required import: {declared}");
            self.omitted.insert(declared);
            return Ok(());
        }
        if when.is_some_and(|caps| !caps.iter().all(|cap| self.enabled.contains(cap))) {
            return Ok(());
        }
        let name = self.qualify(parent, reference)?;
        if self.seen.contains(&name) {
            return Ok(());
        }
        if self.stack.contains(&name) {
            self.stack.push(name);
            anyhow::bail!("import cycle: {}", self.stack.join(" -> "));
        }
        let (alias, export) = name.split_once(':').unwrap();
        if !self.modules.contains_key(&name) {
            let repo = self.repos.get_mut(alias).unwrap();
            let dir = repo
                .exports
                .modules
                .get(export)
                .with_context(|| format!("unknown export: {name}"))?
                .clone();
            let module: Module = serde_json::from_slice(&repo.read(&dir, "module.json")?)
                .with_context(|| name.clone())?;
            ensure!(module.schema == 2, "unsupported module schema: {name}");
            ensure!(
                module.provides.iter().all(|cap| capability(cap)),
                "invalid capability: {name}"
            );
            self.modules.insert(name.clone(), (dir, module));
        }
        self.stack.push(name.clone());
        for dep in self.modules[&name].1.imports.clone() {
            self.visit(alias, &dep)?;
        }
        self.stack.pop();
        self.seen.insert(name.clone());
        self.order.push(name);
        Ok(())
    }
}

pub struct Resolution {
    pub locations: BTreeMap<String, String>,
    pub outputs: Vec<(String, Output, Vec<u8>)>,
    pub lock: Lock,
    pub local_files: BTreeSet<String>,
    pub fingerprint: String,
}

impl Manifest {
    pub fn resolve(&self, command: &str, store: Storage) -> Result<Resolution> {
        ensure!(self.schema == 2, "unsupported manifest schema");
        validate_sources(&self.sources)?;
        if let Some(format) = &self.format {
            format.validate()?;
        }
        for path in &self.exclude {
            safe(path.strip_suffix('/').unwrap_or(path))?;
        }
        let locked = if command == "update" {
            Lock::empty()
        } else {
            Lock::load(store)?
        };
        if store == Storage::Age {
            let cache = env::var_os("XDG_CACHE_HOME")
                .context("set XDG_CACHE_HOME to a private cache outside the project")?;
            let cache = Path::new(&cache);
            ensure!(cache.is_absolute(), "expected absolute cache path");
            if matches!(command, "update" | "fetch") {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(cache)?;
            }
            ensure!(
                !cache.canonicalize()?.starts_with(env::current_dir()?),
                "expected an existing private cache outside the project"
            );
        }
        let mut graph = Graph {
            manifest: self,
            locked: &locked,
            command,
            repos: BTreeMap::new(),
            inputs: BTreeMap::new(),
            bindings: BTreeMap::new(),
            modules: BTreeMap::new(),
            stack: Vec::new(),
            seen: BTreeSet::new(),
            order: Vec::new(),
            enabled: BTreeSet::new(),
            omitted: BTreeSet::new(),
        };
        // Prefer direct source names even if a provider references the same repository first.
        for import in &self.imports {
            if let Import::Required(name) = import {
                graph.qualify("", name)?;
            }
        }
        // Discover capabilities in rounds so activation never depends on sibling order.
        loop {
            graph.seen.clear();
            graph.order.clear();
            for import in &self.imports {
                graph.visit("", import)?;
            }
            let count = graph.enabled.len();
            for (_, module) in graph.modules.values() {
                graph.enabled.extend(module.provides.iter().cloned());
            }
            if graph.enabled.len() == count {
                break;
            }
        }
        if let Some(name) = self.omit.difference(&graph.omitted).next() {
            anyhow::bail!("unknown optional import: {name}");
        }
        let mut outputs = Vec::new();
        let mut locations = BTreeMap::new();
        for name in std::mem::take(&mut graph.order) {
            let (dir, module) = graph.modules.remove(&name).unwrap();
            let (alias, _) = name.split_once(':').unwrap();
            for mut output in module.outputs {
                for target in [&mut output.extend, &mut output.replace]
                    .into_iter()
                    .flatten()
                {
                    *target = graph.qualify(alias, target)?;
                }
                let repo = graph.repos.get_mut(alias).unwrap();
                let bytes = repo
                    .read(&dir, &output.file)
                    .with_context(|| name.clone())?;
                let path = if dir == "." {
                    output.file.clone()
                } else {
                    format!("{dir}/{}", output.file)
                };
                locations.insert(format!("{name}:{}", output.id), repo.source.location(&path));
                outputs.push((name.clone(), output, bytes));
            }
        }
        let mut lock = Lock::empty();
        let mut local_files = BTreeSet::new();
        let mut current = BTreeMap::new();
        let cwd = env::current_dir()?;
        for (alias, repo) in graph.repos {
            if let Source::Local(root) = &repo.source {
                for file in repo.files.keys() {
                    if let Ok(path) = root.join(file).strip_prefix(&cwd) {
                        ensure!(
                            ![
                                crate::source::LOCK,
                                crate::state::FILE,
                                crate::state::PENDING
                            ]
                            .iter()
                            .any(|p| path == Path::new(&store.path(p))),
                            "generated metadata cannot be a source"
                        );
                        local_files.insert(path.to_string_lossy().into_owned());
                    }
                }
            }
            if alias == "self" {
                current = repo.files;
            } else {
                let pin = repo
                    .source
                    .pin(graph.inputs.remove(&alias).unwrap(), repo.files);
                ensure!(
                    command == "update" || locked.sources.get(&alias) == Some(&pin),
                    "input digest or file set mismatch: {alias}; run update after review"
                );
                lock.sources.insert(alias, pin);
            }
        }
        ensure!(
            command == "update" || lock == locked,
            "stale lock; run update"
        );
        let fingerprint = digest(&serde_json::to_vec(&(&lock, current))?);
        Ok(Resolution {
            locations,
            outputs,
            lock,
            local_files,
            fingerprint,
        })
    }
}
