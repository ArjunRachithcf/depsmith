//! The Pixi adapter: resolves `pixi.toml` and Pixi-managed `pyproject.toml`
//! targets with Pixi inside the stage, preserves Git pins, reports constraint
//! suggestions with availability evidence, and rewrites accepted constraints.
use crate::{
    adapter::{
        pypi_key, Adapter, AdapterSpec, Candidate, Capabilities, ManagedFiles, Support, ToolSpec,
    },
    constraints::{AvailabilityConfig, Declaration, Edit, RegistryConfig},
    process::run_env,
    Error, Result, Target, UpdateOptions,
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};

/// The Pixi adapter. Targets are `pixi.toml` files and `pyproject.toml` files
/// with a `[tool.pixi]` table, other than pixi-build package manifests; Pixi
/// itself resolves in the stage.
pub struct Pixi;

/// The tables that make a Pixi manifest a workspace; `project` is the
/// legacy name.
const WORKSPACE_TABLES: [&str; 2] = ["workspace", "project"];
impl Adapter for Pixi {
    fn spec(&self) -> AdapterSpec {
        AdapterSpec {
            manager: "pixi".into(),
            ecosystems: vec!["conda".into(), "pypi".into()],
            patterns: vec!["pixi.toml".into(), "pyproject.toml".into()],
            // Native configuration and the lock are resolver inputs even when
            // .pixi or the lock is gitignored.
            managed: vec![ManagedFiles {
                manifests: vec!["pixi.toml".into(), "pyproject.toml".into()],
                inputs: vec![".pixi/config.toml".into(), "pixi.lock".into()],
            }],
            skip_dirs: vec![".pixi".into()],
            tools: vec![ToolSpec {
                name: "pixi".into(),
                default: "pixi".into(),
                tested_versions: vec!["0.80.0".into()],

                downloads: crate::provision::pinned("pixi"),
            }],
            capabilities: Capabilities {
                package_selection: Support::Supported,
                constraint_changes: Support::Supported,
                suggestion_acceptance: Support::Supported,
                git_refresh: Support::Supported,
                cooldown: Support::Unsupported(
                    "a common cooldown is not implemented; configure workspace.exclude-newer in the Pixi manifest"
                        .into(),
                ),
                install_validation: Support::Supported,
                lockfile: Support::Supported,
                platforms: Support::Supported,
                // `pixi update NAME` moves a nested package too, as
                // tests/pixi_live.rs shows (ADR 0004).
                precise_update: Support::Unsupported(
                    "pixi update moves a package to the newest release its constraints allow"
                        .into(),
                ),
                transitive_updates: Support::Supported,
            },
        }
    }
    /// Exactly the manifests that own a `pixi.lock`: a `pixi.toml`, or a
    /// `pyproject.toml` with a `[tool.pixi]` table, unless it only declares
    /// a pixi-build package, which Pixi locks with the workspace above it.
    /// A `pixi.toml` that does not parse, or that declares none of these
    /// tables, stays a target so Pixi reports its error.
    fn detects(&self, path: &Path, content: &str) -> bool {
        let parsed = toml::from_str::<toml::Value>(content);
        let pixi = match path.file_name().and_then(|n| n.to_str()) {
            Some("pixi.toml") => {
                let Ok(value) = &parsed else { return true };
                value
            }
            Some("pyproject.toml") => {
                let Some(value) = parsed
                    .as_ref()
                    .ok()
                    .and_then(|v| v.get("tool")?.get("pixi"))
                else {
                    return false;
                };
                value
            }
            _ => return false,
        };
        pixi.get("package").is_none() || has_workspace(pixi)
    }
    fn inventory(&self, root: &Path, target: &Target) -> Result<Vec<crate::Package>> {
        let relative = target.manifest.parent().unwrap().join("pixi.lock");
        let text = match fs::read_to_string(root.join(&relative)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::Invalid(format!(
                    "{}: no {} to scan; create it with `pixi lock` or `depsmith update`",
                    target.id,
                    relative.display()
                )))
            }
            result => result?,
        };
        crate::inventory::pixi_inventory(&text)
    }
    fn select(
        &self,
        root: &Path,
        target: &Target,
        requested: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let declared = self.declarations(root, target)?;
        let mut selected = BTreeMap::new();
        for request in requested {
            let found = declared.iter().find(|d| {
                if d.ecosystem == "pypi" {
                    pypi_key(&d.package) == pypi_key(request)
                } else {
                    d.package.eq_ignore_ascii_case(request.trim())
                }
            });
            if let Some(declaration) = found {
                selected.insert(request.clone(), declaration.package.clone());
            }
        }
        Ok(selected)
    }
    fn declarations(&self, root: &Path, target: &Target) -> Result<Vec<Declaration>> {
        let text = fs::read_to_string(root.join(&target.manifest))?;
        manifest_declarations(&text, is_pyproject(target), &target.manifest)
    }
    fn lock_graph(&self, root: &Path, target: &Target) -> Result<Option<crate::graph::LockGraph>> {
        let lock = root
            .join(target.manifest.parent().unwrap())
            .join("pixi.lock");
        fs::read_to_string(lock)
            .ok()
            .map(|text| crate::inventory::pixi_graph(&text))
            .transpose()
    }
    fn lock_platforms(&self, root: &Path, target: &Target) -> Result<Vec<crate::LockPlatform>> {
        let lock = root
            .join(target.manifest.parent().unwrap())
            .join("pixi.lock");
        match fs::read_to_string(lock) {
            Ok(text) => crate::inventory::pixi_platforms(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }
    /// The projects in `path` entries of PyPI dependency tables (including
    /// features and platform targets) that have a `pyproject.toml`, other
    /// than the target's own manifest.
    fn local_projects(&self, root: &Path, target: &Target) -> Result<Vec<PathBuf>> {
        let parsed: toml::Value = toml::from_str(&fs::read_to_string(root.join(&target.manifest))?)
            .map_err(|e| Error::Invalid(format!("invalid manifest: {e}")))?;
        let mut paths = vec![];
        path_dependencies(&parsed, &mut paths);
        let base = target.manifest.parent().unwrap_or(Path::new(""));
        let mut projects: Vec<PathBuf> = vec![];
        for path in paths {
            let mut file = PathBuf::new();
            for component in base.join(path).join("pyproject.toml").components() {
                match component {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        file.pop();
                    }
                    other => file.push(other),
                }
            }
            if file != target.manifest && root.join(&file).is_file() && !projects.contains(&file) {
                projects.push(file);
            }
        }
        Ok(projects)
    }
    fn rewrite(&self, stage: &Path, target: &Target, edits: &[Edit]) -> Result<()> {
        if edits.is_empty() {
            return Ok(());
        }
        if let Some(edit) = edits.iter().find(|e| e.declaration.file != target.manifest) {
            return Err(Error::Invalid(format!(
                "{}: {} is not this target's manifest",
                target.id,
                edit.declaration.file.display()
            )));
        }
        let path = stage.join(&target.manifest);
        let text = rewrite_manifest(&fs::read_to_string(&path)?, is_pyproject(target), edits)?;
        fs::write(path, text)?;
        Ok(())
    }
    /// Conda packages are looked up with `pixi search` against the manifest's
    /// channels, PyPI packages on its indexes, both under its `exclude-newer`.
    fn availability(&self, root: &Path, target: &Target) -> Result<AvailabilityConfig> {
        let parsed: toml::Value = toml::from_str(&fs::read_to_string(root.join(&target.manifest))?)
            .map_err(|e| Error::Invalid(format!("invalid manifest: {e}")))?;
        let pixi = if is_pyproject(target) {
            parsed
                .get("tool")
                .and_then(|v| v.get("pixi"))
                .ok_or_else(|| Error::Invalid(format!("{}: no [tool.pixi] table", target.id)))?
        } else {
            &parsed
        };
        let registries = BTreeMap::from([
            (
                "conda".to_owned(),
                RegistryConfig::PixiSearch {
                    manifest: target.manifest.clone(),
                },
            ),
            (
                "pypi".to_owned(),
                RegistryConfig::PypiSimple {
                    indexes: crate::pypi::index_urls(pixi),
                },
            ),
        ]);
        Ok(AvailabilityConfig {
            registries,
            exclude_newer: WORKSPACE_TABLES
                .iter()
                .find_map(|table| pixi.get(table)?.get("exclude-newer"))
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)),
        })
    }
    fn prepare(&self, stage: &Path, target: &Target, options: &UpdateOptions) -> Result<Candidate> {
        let manifest = stage.join(&target.manifest);
        let content = fs::read_to_string(&manifest)?;
        let parsed: toml::Value = toml::from_str(&content)
            .map_err(|e| Error::Invalid(format!("invalid manifest: {e}")))?;
        // A pixi.toml without a workspace is some other tool's file that stays
        // a target so Pixi reports it (see `detects`); its `path` keys are not
        // dependencies.
        let pyproject = is_pyproject(target);
        if pyproject || has_workspace(&parsed) {
            validate_dependency_paths(
                &parsed,
                pyproject,
                manifest.parent().unwrap(),
                stage,
                false,
            )?;
        }
        let layout = crate::working_tree::Layout::new([&self.spec()]);
        for relative in crate::working_tree::walk(stage, &layout)?.files {
            if relative
                .file_name()
                .is_some_and(|n| n == "pyproject.toml" || n == "pixi.toml")
            {
                let path = stage.join(&relative);
                if path == manifest {
                    continue;
                }
                let value: toml::Value = toml::from_str(&fs::read_to_string(&path)?)
                    .map_err(|e| Error::Invalid(format!("invalid staged manifest: {e}")))?;
                let pyproject = relative.file_name().is_some_and(|n| n == "pyproject.toml");
                if !pyproject && !has_workspace(&value) {
                    continue;
                }
                // Other manifests can name paths the stage lacks, such as an
                // uninitialised submodule; Pixi reports them if it needs them.
                validate_dependency_paths(&value, pyproject, path.parent().unwrap(), stage, true)?;
            }
        }
        if options.upgrade && options.packages.is_empty() {
            return Err(Error::Invalid(
                "constraint changes require explicitly selected direct packages".into(),
            ));
        }
        let lock = target.manifest.parent().unwrap().join("pixi.lock");
        let before_text = fs::read_to_string(stage.join(&lock)).ok();
        let before = before_text
            .as_deref()
            .map(crate::inventory::pixi_inventory)
            .transpose()?
            .unwrap_or_default();
        // Source metadata can require a solve environment even for a lock-only
        // update. Let Pixi create it inside this disposable stage; forcing
        // --no-install rejects editable/dynamic PyPI dependencies.
        let mut args = vec![
            if options.upgrade { "upgrade" } else { "update" }.into(),
            "--manifest-path".into(),
            manifest.to_string_lossy().into(),
        ];
        // `pixi update` names packages as the lock records them, so a PyPI
        // package declared as `GitPython` is updated as `gitpython`.
        args.extend(options.packages.iter().map(|name| {
            let held = before.iter().any(|p| p.name == *name);
            before
                .iter()
                .find(|p| {
                    !options.upgrade
                        && !held
                        && p.ecosystem == "pypi"
                        && pypi_key(&p.name) == pypi_key(name)
                })
                .map_or_else(|| name.clone(), |p| p.name.clone())
        }));
        // A plain update would move Git pins: update every other package.
        if options.packages.is_empty() && !options.upgrade && !options.refresh_git {
            let git = git_artifacts(&before);
            let pinned = |name: &str| {
                before
                    .iter()
                    .any(|p| p.name == name && git.contains(&p.artifact))
            };
            if !git.is_empty() {
                let others: std::collections::BTreeSet<&str> = before
                    .iter()
                    .map(|p| p.name.as_str())
                    .filter(|name| !pinned(name))
                    .collect();
                args.extend(others.into_iter().map(str::to_owned));
            }
        }
        run_env(
            &options.tool("pixi"),
            &args,
            stage,
            options.timeout_seconds,
            options.tool_env("pixi"),
        )?;
        let after_text = fs::read_to_string(stage.join(&lock))?;
        let after = crate::inventory::pixi_inventory(&after_text)?;
        if !options.refresh_git
            && git_artifacts(&before) != git_artifacts(&after)
            && before_text.is_some()
        {
            return Err(Error::Policy(
                "backend moved Git resolutions; select --refresh-git explicitly".into(),
            ));
        }
        if !options.upgrade && fs::read_to_string(&manifest)? != content {
            return Err(Error::Policy(
                "backend unexpectedly changed the manifest".into(),
            ));
        }
        run_env(
            &options.tool("pixi"),
            &[
                "lock".into(),
                "--manifest-path".into(),
                manifest.to_string_lossy().into(),
                "--check".into(),
            ],
            stage,
            options.timeout_seconds,
            options.tool_env("pixi"),
        )?;
        if fs::read_to_string(stage.join(&lock))? != after_text {
            return Err(Error::Operation(
                "lock consistency check changed the candidate".into(),
            ));
        }
        let mut validation = vec![format!("{}: resolved and lock-consistent", target.id)];
        if options.install {
            run_env(
                &options.tool("pixi"),
                &[
                    "install".into(),
                    "--manifest-path".into(),
                    manifest.to_string_lossy().into(),
                    "--locked".into(),
                ],
                stage,
                options.timeout_seconds,
                options.tool_env("pixi"),
            )?;
            validation.push(format!(
                "{}: default environment installed on host",
                target.id
            ));
        }
        Ok(Candidate {
            files: vec![target.manifest.clone(), lock],
            suggestions: vec![],
            unresolved: vec![],
            before,
            baseline_available: before_text.is_some(),
            after,
            validation,
        })
    }
}
fn is_pyproject(target: &Target) -> bool {
    target
        .manifest
        .file_name()
        .is_some_and(|n| n == "pyproject.toml")
}

fn git_artifacts(packages: &[crate::Package]) -> std::collections::BTreeSet<String> {
    packages
        .iter()
        .filter(|p| p.artifact.starts_with("git+") || p.artifact.contains(".git"))
        .map(|p| p.artifact.clone())
        .collect()
}

/// The `path` of every entry of the `pypi-dependencies` tables in `value`.
fn path_dependencies<'a>(value: &'a toml::Value, output: &mut Vec<&'a str>) {
    for (key, val) in value.as_table().into_iter().flatten() {
        if key == "pypi-dependencies" {
            output.extend(
                val.as_table()
                    .into_iter()
                    .flatten()
                    .filter_map(|(_, spec)| spec.get("path")?.as_str()),
            );
        } else {
            path_dependencies(val, output);
        }
    }
}

/// The ecosystem of the entries of a Pixi dependency table named `key`.
fn table_ecosystem(key: &str) -> Option<&'static str> {
    match key {
        "dependencies" | "host-dependencies" | "build-dependencies" => Some("conda"),
        "pypi-dependencies" => Some("pypi"),
        _ => None,
    }
}

/// Declarations in Pixi dependency tables, including features and platform
/// targets, in key order. `path` is the table path of `value`. Path, Git and
/// other specs without a version string have an empty requirement.
fn table_declarations(value: &toml::Value, path: &str, file: &Path, output: &mut Vec<Declaration>) {
    for (key, val) in value.as_table().into_iter().flatten() {
        let location = format!("{path}{key}");
        let Some(ecosystem) = table_ecosystem(key) else {
            table_declarations(val, &format!("{location}."), file, output);
            continue;
        };
        for (name, spec) in val.as_table().into_iter().flatten() {
            let version = spec.as_str().or_else(|| spec.get("version")?.as_str());
            output.push(Declaration {
                ecosystem: ecosystem.into(),
                package: name.clone(),
                requirement: version.unwrap_or_default().into(),
                file: file.into(),
                location: location.clone(),
            });
        }
    }
}

/// Every direct dependency declared in the manifest `text`: Pixi tables
/// first, then the standard `[project]` and `[dependency-groups]` requirements
/// of a `pyproject.toml` target. Direct URLs count as unversioned.
fn manifest_declarations(text: &str, pyproject: bool, file: &Path) -> Result<Vec<Declaration>> {
    let parsed: toml::Value =
        toml::from_str(text).map_err(|e| Error::Invalid(format!("invalid manifest: {e}")))?;
    let mut output = vec![];
    if !pyproject {
        table_declarations(&parsed, "", file, &mut output);
        return Ok(output);
    }
    if let Some(pixi) = parsed.get("tool").and_then(|t| t.get("pixi")) {
        table_declarations(pixi, "tool.pixi.", file, &mut output);
    }
    output.extend(crate::pyproject::declarations(text, file, &[])?);
    Ok(output)
}

fn rewrite_tables(
    table: &mut dyn toml_edit::TableLike,
    path: &str,
    change: &mut crate::pyproject::Change,
) {
    for (key, item) in table.iter_mut() {
        let location = format!("{path}{}", key.get());
        let Some(children) = item.as_table_like_mut() else {
            continue;
        };
        if table_ecosystem(key.get()).is_none() {
            rewrite_tables(children, &format!("{location}."), change);
            continue;
        }
        for (dependency, spec) in children.iter_mut() {
            let value = if spec.is_str() {
                spec.as_value_mut()
            } else {
                spec.as_table_like_mut()
                    .and_then(|t| t.get_mut("version"))
                    .and_then(|v| v.as_value_mut())
                    .filter(|v| v.is_str())
            };
            let Some(value) = value else {
                continue;
            };
            let old = value.as_str().unwrap().to_owned();
            if let Some(new) = change(&location, dependency.get(), &old) {
                crate::pyproject::replace_string(value, &new);
            }
        }
    }
}

/// Apply `edits` to the manifest `text`, keeping comments and layout. Every
/// edit must name a declaration [`manifest_declarations`] reports for `text`.
fn rewrite_manifest(text: &str, pyproject: bool, edits: &[Edit]) -> Result<String> {
    let mut document: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| Error::Invalid(format!("invalid manifest: {e}")))?;
    let mut pending: Vec<&Edit> = edits.iter().collect();
    {
        let mut change = |location: &str, package: &str, old: &str| {
            let index = pending.iter().position(|e| {
                let d = &e.declaration;
                d.location == location && d.package == package && d.requirement == old
            })?;
            Some(pending.swap_remove(index).requirement.clone())
        };
        if !pyproject {
            rewrite_tables(document.as_table_mut(), "", &mut change);
        } else {
            if let Some(pixi) = document
                .get_mut("tool")
                .and_then(|t| t.get_mut("pixi"))
                .and_then(|p| p.as_table_like_mut())
            {
                rewrite_tables(pixi, "tool.pixi.", &mut change);
            }
            crate::pyproject::rewrite(&mut document, &mut change, &[]);
        }
    }
    if let Some(edit) = pending.first() {
        return Err(crate::adapter::undeclared(&edit.declaration));
    }
    Ok(document.to_string())
}

/// Whether a pixi table set declares a workspace, under either name.
fn has_workspace(pixi: &toml::Value) -> bool {
    WORKSPACE_TABLES.iter().any(|t| pixi.get(t).is_some())
}

/// Checks the local dependency paths of a manifest. Tables for other tools
/// (`[tool.*]` in either manifest kind) can hold `path` keys that are not
/// dependencies, such as a build's version file, so only pixi's own tables
/// and, in a pyproject.toml, the standard dependency tables are checked.
/// With `missing_ok`, a path absent from the stage passes unless it escapes.
fn validate_dependency_paths(
    value: &toml::Value,
    pyproject: bool,
    base: &Path,
    stage: &Path,
    missing_ok: bool,
) -> Result<()> {
    let Some(table) = value.as_table() else {
        return Ok(());
    };
    if !pyproject {
        return table
            .iter()
            .filter(|(key, _)| *key != "tool")
            .try_for_each(|(_, v)| validate_paths(v, base, stage, missing_ok));
    }
    let pixi = value.get("tool").and_then(|t| t.get("pixi"));
    ["project", "dependency-groups", "build-system"]
        .iter()
        .filter_map(|key| table.get(*key))
        .chain(pixi)
        .try_for_each(|v| validate_paths(v, base, stage, missing_ok))
}

/// Where a local dependency location falls relative to the stage.
enum Place {
    Inside,
    Missing,
    Escapes,
}

/// Where a local `location` resolves from `base`, relative to the canonical
/// `stage`. An absent location is missing only when its longest existing
/// prefix resolves inside the stage and the rest is plain names: a `..` after
/// a dangling link could leave the stage once a tool creates the link's target.
fn place(location: &str, base: &Path, stage: &Path) -> Result<Place> {
    let full = base.join(location);
    if let Ok(resolved) = crate::working_tree::canonical(&full) {
        return Ok(if resolved.starts_with(stage) {
            Place::Inside
        } else {
            Place::Escapes
        });
    }
    if location.starts_with('~') {
        return Ok(Place::Escapes);
    }
    let existing = full
        .ancestors()
        .skip(1)
        .find_map(|a| Some((a, crate::working_tree::canonical(a).ok()?)));
    Ok(match existing {
        Some((prefix, resolved))
            if resolved.starts_with(stage)
                && full
                    .strip_prefix(prefix)
                    .is_ok_and(crate::working_tree::contained) =>
        {
            Place::Missing
        }
        _ => Place::Escapes,
    })
}

fn validate_paths(value: &toml::Value, base: &Path, stage: &Path, missing_ok: bool) -> Result<()> {
    // Compare canonical spellings on both sides (e.g. macOS /var -> /private/var).
    let stage = &crate::working_tree::canonical(stage)?;
    match value {
        toml::Value::Table(t) => {
            for (key, v) in t {
                if key == "path" {
                    if let Some(p) = v.as_str() {
                        match place(p, base, stage)? {
                            Place::Missing if !missing_ok => {
                                return Err(Error::Invalid(format!(
                                    "local path unavailable in stage: {p}"
                                )));
                            }
                            Place::Escapes => {
                                return Err(Error::Invalid(format!(
                                    "local dependency escapes the repository: {p}"
                                )));
                            }
                            Place::Inside | Place::Missing => {}
                        }
                    }
                }
                validate_paths(v, base, stage, missing_ok)?;
            }
        }
        toml::Value::Array(a) => {
            for v in a {
                validate_paths(v, base, stage, missing_ok)?;
            }
        }
        toml::Value::String(s) if s.contains("file:") => {
            return Err(Error::Invalid("file: dependency URLs are not relocatable; use a repository-relative path declaration".into()));
        }
        toml::Value::String(s) => {
            if let Some((_, location)) = s.split_once(" @ ") {
                if location.starts_with('.')
                    || location.starts_with('/')
                    || location.as_bytes().get(1) == Some(&b':')
                {
                    match place(location, base, stage)? {
                        Place::Missing if !missing_ok => {
                            return Err(Error::Invalid(
                                "dependency reference is unavailable in stage".into(),
                            ));
                        }
                        Place::Escapes => {
                            return Err(Error::Invalid(
                                "dependency reference escapes stage".into(),
                            ));
                        }
                        Place::Inside | Place::Missing => {}
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn declared(file: &str, manifest: &str) -> Vec<Declaration> {
        manifest_declarations(manifest, file == "pyproject.toml", Path::new(file)).unwrap()
    }

    /// Declarations whose requirement can exclude newer releases, as
    /// (package, requirement, ecosystem), without duplicates.
    fn capped(file: &str, manifest: &str) -> Vec<(String, String, String)> {
        let mut output = vec![];
        for d in declared(file, manifest) {
            let scheme = crate::ecosystem::scheme(&d.ecosystem).unwrap();
            let key = (d.package, d.requirement, d.ecosystem);
            if !key.1.is_empty() && scheme.caps_newer(&key.1) && !output.contains(&key) {
                output.push(key);
            }
        }
        output
    }

    /// Rewrite every versioned declaration of `name` with `change`.
    fn rewritten(
        file: &str,
        manifest: &str,
        name: &str,
        change: impl Fn(&str) -> String,
    ) -> (String, Vec<Declaration>) {
        let edits: Vec<Edit> = declared(file, manifest)
            .into_iter()
            .filter(|d| {
                !d.requirement.is_empty()
                    && if d.ecosystem == "pypi" {
                        pypi_key(&d.package) == pypi_key(name)
                    } else {
                        d.package.eq_ignore_ascii_case(name)
                    }
            })
            .map(|d| Edit {
                requirement: change(&d.requirement),
                declaration: d,
                comment: None,
            })
            .collect();
        let text = rewrite_manifest(manifest, file == "pyproject.toml", &edits).unwrap();
        (text, edits.into_iter().map(|e| e.declaration).collect())
    }

    #[test]
    fn accepted_requirements_keep_comments_layout_and_ecosystem() {
        let manifest = r#"[dependencies]
ruff = "==0.15.22"      # pinned due to ruff syntax/rule updates
[feature.lint.dependencies]
ruff = { version = "==0.15.22", channel = "conda-forge" }
[pypi-dependencies]
Six = "==1.15.0" # keep
local = { path = "local", editable = true }
"#;
        let (text, edited) = rewritten("pixi.toml", manifest, "RUFF", |old| format!("{old}.1"));
        let places: Vec<_> = edited
            .iter()
            .map(|d| (d.ecosystem.as_str(), d.location.as_str()))
            .collect();
        assert_eq!(
            places,
            [
                ("conda", "dependencies"),
                ("conda", "feature.lint.dependencies")
            ]
        );
        assert_eq!(
            text,
            manifest
                .replace(r#"ruff = "==0.15.22"  "#, r#"ruff = "==0.15.22.1"  "#)
                .replace(r#"version = "==0.15.22""#, r#"version = "==0.15.22.1""#)
        );
        let (text, edited) = rewritten("pixi.toml", manifest, "six", |_| "==1.17.0".into());
        assert_eq!(edited[0].ecosystem, "pypi");
        assert!(text.contains("Six = \"==1.17.0\" # keep\n"), "{text}");
        let local = declared("pixi.toml", manifest)
            .into_iter()
            .find(|d| d.package == "local")
            .unwrap();
        assert_eq!(local.requirement, "");
        let pyproject = r#"[project]
dependencies = [
  "Six[socks] (==1.15.0) ; python_version < '3.12'", # keep
  'urllib3>=1.26,<2',
  "direct @ https://example.invalid/direct-1.0.tar.gz",
]
[project.optional-dependencies]
extra = ["six==1.15.0"]
[dependency-groups]
dev = ["six ==1.15.0", { include-group = "extra" }]
"#;
        let (text, edited) = rewritten("pyproject.toml", pyproject, "six", |old| {
            assert_eq!(old, "==1.15.0");
            "==1.17.0".into()
        });
        let locations: Vec<_> = edited.iter().map(|d| d.location.as_str()).collect();
        assert_eq!(
            locations,
            [
                "project.dependencies[0]",
                "project.optional-dependencies.extra[0]",
                "dependency-groups.dev[0]"
            ]
        );
        assert_eq!(text, pyproject.replace("==1.15.0", "==1.17.0"));
        let (text, _) = rewritten("pyproject.toml", pyproject, "urllib3", |_| "<3".into());
        assert!(text.contains("'urllib3<3',"), "{text}");
        let direct = declared("pyproject.toml", pyproject)
            .into_iter()
            .find(|d| d.package == "direct")
            .unwrap();
        assert_eq!(direct.requirement, "");
        let pyproject = "[tool.pixi.dependencies]\nruff = '==1' # c\n";
        let (text, edited) = rewritten("pyproject.toml", pyproject, "ruff", |_| "==2".into());
        assert_eq!(edited[0].location, "tool.pixi.dependencies");
        assert_eq!(text, "[tool.pixi.dependencies]\nruff = '==2' # c\n");
    }

    #[test]
    fn edits_must_name_a_declaration_of_the_manifest() {
        let manifest = "[dependencies]\nruff = \"==1\"\n";
        let mut declaration = declared("pixi.toml", manifest).remove(0);
        declaration.requirement = "==0".into();
        let edit = Edit {
            declaration,
            requirement: "==2".into(),
            comment: None,
        };
        let error = rewrite_manifest(manifest, false, &[edit]).unwrap_err();
        assert!(
            matches!(&error, Error::Invalid(m) if m.contains("is not declared at dependencies")),
            "{error}"
        );
    }

    /// macOS temp directories sit behind a symlink (/var -> /private/var), so the
    /// stage path and canonical dependency paths differ in spelling.
    #[cfg(unix)]
    #[test]
    fn local_paths_inside_a_symlinked_stage_are_accepted() {
        let real = tempfile::tempdir().unwrap();
        fs::create_dir(real.path().join("local")).unwrap();
        let aliases = tempfile::tempdir().unwrap();
        let alias = aliases.path().join("stage");
        std::os::unix::fs::symlink(real.path(), &alias).unwrap();
        let manifest: toml::Value =
            toml::from_str("[pypi-dependencies]\nlocal = { path = \"local\" }\n").unwrap();
        validate_paths(&manifest, &alias, &alias, false).unwrap();
        let escape: toml::Value =
            toml::from_str("[pypi-dependencies]\nout = { path = \"..\" }\n").unwrap();
        assert!(validate_paths(&escape, &alias, &alias, false).is_err());
    }

    #[test]
    fn pyproject_standard_requirements_are_pypi_constraints() {
        let manifest = r#"
[project]
dependencies = [
  "requests>=2,<3",
  "six==1.15.0; python_version < '3.12'",
  "urllib3[socks] (<2)",
  "floor>=1",
  "bare",
  "direct @ https://example.invalid/direct-1.0.tar.gz",
]
[project.optional-dependencies]
extra = ["compatible ~=1.4"]
[dependency-groups]
lint = ["ruff==0.15.22", { include-group = "extra" }]
[tool.pixi.dependencies]
python = "3.12.*"
"#;
        let expected = [
            ("python", "3.12.*", "conda"),
            ("requests", ">=2,<3", "pypi"),
            ("six", "==1.15.0", "pypi"),
            ("urllib3", "<2", "pypi"),
            ("compatible", "~=1.4", "pypi"),
            ("ruff", "==0.15.22", "pypi"),
        ]
        .map(|(n, r, e)| (n.to_owned(), r.to_owned(), e.to_owned()));
        assert_eq!(capped("pyproject.toml", manifest), expected);
    }

    #[test]
    fn lower_bounds_alone_never_block_newer_releases() {
        let manifest = r#"
[dependencies]
floor = ">=4.0.0"
strict = ">3"
excluded = "!=1.2"
any = "*"
ceiling = "<=12.9.0"
exact = "==5.1.0"
bare = "2.17"
prefix = "1.2.*"
conda-fuzzy = "=1.2"
range = ">=3.8,<4"
open-alternative = "1.0|>=2"
bounded-alternatives = "1.0|2.*"
[pypi-dependencies]
compatible = "~=1.4"
table-floor = { version = ">=3.8" }
table-ceiling = { version = "<2" }
"#;
        let mut names: Vec<String> = capped("pixi.toml", manifest)
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "bare",
                "bounded-alternatives",
                "ceiling",
                "compatible",
                "conda-fuzzy",
                "exact",
                "prefix",
                "range",
                "table-ceiling"
            ]
        );
    }
}
