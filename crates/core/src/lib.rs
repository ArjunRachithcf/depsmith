//! depsmith's engine: discover targets in a repository, prepare a reviewable
//! proposal by resolving each target inside a stage with its native package
//! manager, optionally scan it for vulnerabilities, and apply it exactly as
//! reviewed.
//!
//! The CLI and the Python API are thin layers over this crate. Terms follow
//! the project glossary (`CONTEXT.md`).
//!
//! ```no_run
//! use depsmith_core::{apply, discover, Engine, UpdateOptions};
//!
//! let repo = tempfile::tempdir()?;
//! std::fs::write(repo.path().join("pixi.toml"), "[workspace]\nname = 'demo'\n")?;
//! let targets: Vec<String> = discover(repo.path())?.into_iter().map(|t| t.id).collect();
//!
//! let options = UpdateOptions { pixi: "pixi".into(), ..Default::default() };
//! let proposal = Engine::default().prepare(repo.path(), &targets, options)?;
//! // Review proposal.changes, .dependencies and .suggestions, then write it:
//! if proposal.failures.is_empty() && !proposal.changes.is_empty() {
//!     apply(&proposal, false)?;
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
/// The adapter contract implemented by each package manager integration.
pub mod adapter;
/// The Cargo adapter: `Cargo.lock` owners (workspaces and standalone crates).
pub mod cargo;
/// The conda adapter: `environment.yml` targets locked with conda-lock.
pub mod conda;
mod conda_version;
pub mod conformance;
mod constraint;
pub mod constraints;
mod cutoff;
mod ecosystem;
/// Lock graphs: what each locked package requires, and the dependency paths
/// from declared dependencies to it.
pub mod graph;
mod http;
/// Impact analysis: what a lock change moves, the packages it affects, and
/// the two sides of a comparison.
pub mod impact;
/// Reading resolved packages and lock graphs from lockfiles.
pub mod inventory;
mod model;
/// The npm adapter: `package.json` packages locked with `package-lock.json`.
pub mod npm;
mod pep440;
/// The Pixi adapter: `pixi.toml` and Pixi-managed `pyproject.toml` targets.
pub mod pixi;
/// Running package managers and scanners: timeouts, cancellation of whole
/// process trees, and redacted diagnostics.
pub mod process;
/// Downloading missing native tools, with consent, into a checksum-verified cache.
pub mod provision;
mod pypi;
mod pyproject;
/// Vulnerability scanning of inventories.
pub mod scan;
mod scm;
mod security;
/// The uv adapter: `pyproject.toml` projects locked with `uv.lock`.
pub mod uv;
mod working_tree;
use adapter::Adapter;
pub use model::*;
use std::{collections::BTreeMap, fs, path::Path};

/// How many times a security update aims past a fix release that newer
/// advisories affect before it fails.
const AIM_PAST_ROUNDS: usize = 3;

/// Discovers targets and prepares proposals with a set of adapters. The
/// default engine has the Pixi, GitHub Actions, Cargo, conda and uv adapters.
pub struct Engine {
    adapters: Vec<(Box<dyn Adapter>, adapter::AdapterSpec)>,
}
impl Default for Engine {
    fn default() -> Self {
        Self::new(vec![
            Box::new(pixi::Pixi),
            Box::new(actions::Actions::default()),
            Box::new(cargo::Cargo::default()),
            Box::new(conda::Conda),
            Box::new(uv::Uv::default()),
            Box::new(npm::Npm::default()),
        ])
    }
}
/// Discover targets under `root` with the default adapters, skipping ignored,
/// environment and cache directories.
///
/// ```
/// let repo = tempfile::tempdir()?;
/// std::fs::write(repo.path().join("pixi.toml"), "[workspace]\nname = 'demo'\n")?;
/// let targets = depsmith_core::discover(repo.path())?;
/// assert_eq!(targets[0].id, "pixi:pixi.toml");
/// # Ok::<(), depsmith_core::Error>(())
/// ```
///
/// # Errors
///
/// Returns an error when `root` cannot be read.
pub fn discover(root: &Path) -> Result<Vec<Target>> {
    Engine::default().discover(root)
}
impl Engine {
    /// An engine with exactly these adapters.
    pub fn new(adapters: Vec<Box<dyn Adapter>>) -> Self {
        Self {
            adapters: adapters
                .into_iter()
                .map(|adapter| {
                    let spec = adapter.spec();
                    (adapter, spec)
                })
                .collect(),
        }
    }
    /// Every adapter's spec: discovery, staging, tools and capabilities.
    pub fn specs(&self) -> Vec<adapter::AdapterSpec> {
        self.adapters.iter().map(|(_, spec)| spec.clone()).collect()
    }
    /// Unsupported requests fail; restrictive ones (cooldown) also fail when not
    /// applicable, since ignoring them would relax policy. Other inapplicable
    /// requests are returned as notes for the proposal's validation record.
    fn enforce_capabilities(
        &self,
        targets: &[Target],
        options: &UpdateOptions,
    ) -> Result<Vec<String>> {
        use adapter::Support;
        let mut notes = vec![];
        for target in targets {
            let capabilities = self.spec(target).capabilities.clone();
            let selectable = capabilities.package_selection == Support::Supported;
            let requested = [
                (
                    options.cooldown_days.is_some(),
                    "--cooldown-days",
                    capabilities.cooldown,
                    true,
                ),
                (
                    options.install,
                    "--install",
                    capabilities.install_validation,
                    false,
                ),
                (
                    options.refresh_git,
                    "--refresh-git",
                    capabilities.git_refresh,
                    false,
                ),
                (
                    options.upgrade,
                    "--upgrade",
                    capabilities.constraint_changes,
                    false,
                ),
                (
                    !options.packages.is_empty(),
                    "package selection",
                    capabilities.package_selection,
                    false,
                ),
                (
                    !options.accept.is_empty(),
                    "--accept",
                    capabilities.suggestion_acceptance,
                    false,
                ),
            ];
            for (asked, name, support, restrictive) in requested {
                match support {
                    _ if !asked => {}
                    Support::Supported => {}
                    Support::NotApplicable if !restrictive => notes.push(format!(
                        "{}: {name} not applicable to {}",
                        target.id, target.manager
                    )),
                    Support::NotApplicable => {
                        return Err(Error::Invalid(format!(
                            "{}: {name} cannot be enforced by the {} adapter",
                            target.id, target.manager
                        )))
                    }
                    Support::Unsupported(hint) => {
                        return Err(Error::Invalid(format!(
                            "{}: {name} is not supported by the {} adapter: {hint}",
                            target.id, target.manager
                        )))
                    }
                }
            }
            // Without a precise update, each package moves as far as its
            // constraints allow (see `precise_fallback`), which needs package
            // selection; without either it would move everything.
            match &capabilities.precise_update {
                _ if options.precise.is_empty() => {}
                Support::Supported => {}
                Support::Unsupported(hint) if !selectable => {
                    return Err(Error::Invalid(format!(
                        "{}: precise update is not supported by the {} adapter: {hint}",
                        target.id, target.manager
                    )))
                }
                // `precise_fallback` notes how far each package moves.
                Support::Unsupported(_) | Support::NotApplicable => {}
            }
        }
        Ok(notes)
    }
    /// The options `target` resolves with when it cannot honour `precise`,
    /// and a note for each request it moves differently: without a precise
    /// update its packages are updated by name, bypassing selection since
    /// they may be transitive; where it is not applicable they are dropped.
    /// Declarations are never edited to make up for it.
    fn precise_fallback(
        &self,
        target: &Target,
        mut options: UpdateOptions,
    ) -> (UpdateOptions, Vec<String>) {
        use adapter::Support;
        let mut notes = vec![];
        match self.spec(target).capabilities.precise_update {
            Support::Supported => {}
            Support::Unsupported(_) => {
                for request in std::mem::take(&mut options.precise) {
                    notes.push(format!(
                        "{}: {} has no precise update; {} moves to the newest release its \
                         constraints allow, not {}",
                        target.id, target.manager, request.package, request.version
                    ));
                    if !options.packages.contains(&request.package) {
                        options.packages.push(request.package);
                    }
                }
            }
            Support::NotApplicable if !options.precise.is_empty() => {
                notes.push(format!(
                    "{}: precise update not applicable to {}",
                    target.id, target.manager
                ));
                options.precise.clear();
            }
            Support::NotApplicable => {}
        }
        (options, notes)
    }
    fn adapter(&self, target: &Target) -> &dyn Adapter {
        self.adapters
            .iter()
            .find(|(_, spec)| spec.manager == target.manager)
            .map(|(adapter, _)| adapter.as_ref())
            .expect("discovered targets always have a registered adapter")
    }
    fn spec(&self, target: &Target) -> &adapter::AdapterSpec {
        self.adapters
            .iter()
            .find(|(_, spec)| spec.manager == target.manager)
            .map(|(_, spec)| spec)
            .expect("discovered targets always have a registered adapter")
    }
    fn layout(&self) -> working_tree::Layout {
        working_tree::Layout::new(self.adapters.iter().map(|(_, spec)| spec))
    }
    /// Discover targets under `root` with this engine's adapters.
    ///
    /// # Errors
    ///
    /// Returns an error when `root` cannot be read.
    pub fn discover(&self, root: &Path) -> Result<Vec<Target>> {
        let root = working_tree::canonical(root)?;
        let mut targets = vec![];
        for path in working_tree::walk(&root, &self.layout())?.files {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let mut content = None;
            for (adapter, spec) in &self.adapters {
                if !spec
                    .patterns
                    .iter()
                    .any(|p| working_tree::matches_pattern(p, name))
                {
                    continue;
                }
                // Read each candidate once; files that are not UTF-8 text are
                // not manifests of any supported package manager.
                let text = content.get_or_insert_with(|| {
                    fs::read(root.join(&path))
                        .map(|bytes| String::from_utf8(bytes).ok())
                        .map_err(Error::from)
                });
                let text = match text {
                    Ok(Some(text)) => text,
                    Ok(None) => break,
                    Err(_) => {
                        return Err(Error::Operation(format!("cannot read {}", path.display())))
                    }
                };
                if adapter.detects_in(&root, &path, text) {
                    targets.push(Target {
                        id: format!(
                            "{}:{}",
                            spec.manager,
                            path.to_string_lossy().replace('\\', "/")
                        ),
                        manager: spec.manager.clone(),
                        manifest: path.clone(),
                    });
                }
            }
        }
        Ok(targets)
    }
    /// Prepare a proposal for the `selected` target identifiers under `root`.
    ///
    /// Options are validated and checked against each adapter's capabilities, and
    /// `--package`/`--accept` names against the declared direct dependencies,
    /// before any package manager runs. Precise updates may name transitive
    /// packages, so they are not checked against declarations; where an
    /// adapter has no precise update, the proposal notes how far each package
    /// moves instead. Each target is then resolved in a stage shared by the
    /// whole run, restored to that target's inputs beforehand; the
    /// repository is not modified. A target that cannot be prepared is
    /// recorded in [`Proposal::failures`] instead of failing the whole call.
    ///
    /// ```
    /// use depsmith_core::{Engine, UpdateOptions};
    ///
    /// let repo = tempfile::tempdir()?;
    /// std::fs::write(repo.path().join("pixi.toml"), "[workspace]\nname = 'demo'\n")?;
    /// let options = UpdateOptions { pixi: "no-such-pixi".into(), ..Default::default() };
    /// let proposal = Engine::default().prepare(repo.path(), &["pixi:pixi.toml".into()], options)?;
    /// // The missing package manager is a per-target failure, not an error.
    /// assert_eq!(proposal.failures.len(), 1);
    /// assert_eq!(proposal.exit_code(true), 3);
    /// # Ok::<(), depsmith_core::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`Error::Invalid`] for invalid options, no or unknown targets,
    /// unsupported requested capabilities, or selected packages that are not
    /// direct dependencies of any selected target.
    pub fn prepare(
        &self,
        root: &Path,
        selected: &[String],
        mut options: UpdateOptions,
    ) -> Result<Proposal> {
        let root = working_tree::canonical(root)?;
        // A security update is decided and verified by scanning.
        options.scan |= options.security_only;
        options.validate()?;
        let found = self.discover(&root)?;
        if selected.is_empty() {
            return Err(Error::Invalid(
                "select target IDs explicitly or configure targets".into(),
            ));
        }
        let mut targets = vec![];
        for id in selected {
            let target = found
                .iter()
                .find(|t| &t.id == id)
                .ok_or_else(|| Error::Invalid(format!("unknown target: {id}")))?;
            if !targets.contains(target) {
                targets.push(target.clone());
            }
        }
        let mut notes = self.enforce_capabilities(&targets, &options)?;
        notes.extend(self.use_cached_tools(&root, &targets, &mut options));
        // Resolve --package once, against the source manifests, so a typo fails
        // before any backend runs and each target only receives names it declares.
        let mut selections = vec![];
        let mut matched = std::collections::BTreeSet::new();
        for target in &targets {
            if options.packages.is_empty() {
                selections.push(None);
                continue;
            }
            let selected = self
                .adapter(target)
                .select(&root, target, &options.packages)?;
            matched.extend(selected.keys().cloned());
            let mut declared: Vec<_> = selected.into_values().collect();
            declared.dedup();
            selections.push(Some(declared));
        }
        // Accepted names resolve the same way; each target receives the
        // declared spelling, keeping any explicit requirement.
        let acceptances = options
            .accept
            .iter()
            .map(|a| constraint::parse_accept(a))
            .collect::<Result<Vec<_>>>()?;
        let accept_names: Vec<String> = acceptances.iter().map(|a| a.name.clone()).collect();
        let mut accepted = vec![];
        for target in &targets {
            if accept_names.is_empty() {
                accepted.push(vec![]);
                continue;
            }
            let selected = self.adapter(target).select(&root, target, &accept_names)?;
            matched.extend(selected.keys().cloned());
            accepted.push(
                acceptances
                    .iter()
                    .filter_map(|a| {
                        let declared = selected.get(&a.name)?;
                        Some(match &a.requirement {
                            Some(requirement) => format!("{declared}={requirement}"),
                            None => declared.clone(),
                        })
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let unmatched: Vec<_> = options
            .packages
            .iter()
            .chain(&accept_names)
            .filter(|p| !matched.contains(*p))
            .map(String::as_str)
            .collect();
        if !unmatched.is_empty() {
            return Err(Error::Invalid(format!(
                "not a direct dependency of any selected target: {}",
                unmatched.join(", ")
            )));
        }
        let layout = self.layout();
        let (inputs, tree) = working_tree::fingerprint_tree(&root, &layout)?;
        let mut proposal = Proposal {
            schema_version: 1,
            root: root.clone(),
            targets: targets.clone(),
            changes: vec![],
            dependencies: vec![],
            suggestions: vec![],
            unresolved: vec![],
            held_back: vec![],
            failures: vec![],
            validation: vec![],
            scans: vec![],
            security: vec![],
            inputs,
            layout,
        };
        proposal.validation.extend(notes);
        let precise_requested = !options.precise.is_empty();
        let several = targets.len() > 1;
        // One stage for the run: staging restores it to the inputs before
        // each target, so a target never sees what the one before it left.
        let mut stage = working_tree::Stage::new(&root)?;
        for ((target, selection), accept) in targets.into_iter().zip(selections).zip(accepted) {
            let adapter = self.adapter(&target);
            let selected = selection.is_some();
            let mut options = UpdateOptions {
                accept,
                packages: selection.unwrap_or_default(),
                ..options.clone()
            };
            // With several targets, each moves only the precise requests its
            // lock resolves.
            if precise_requested && several {
                if let Ok(locked) = adapter.inventory(&root, &target) {
                    options.precise.retain(|request| {
                        locked
                            .iter()
                            .any(|p| security::same_name(&p.ecosystem, &p.name, &request.package))
                    });
                }
            }
            // What a security update picks its packages with, to pick them
            // again when it aims past a fix release.
            let requested = options.clone();
            let mut security = None;
            if options.security_only {
                match security::select(
                    adapter,
                    &self.spec(&target).capabilities,
                    &root,
                    &target,
                    &options,
                ) {
                    Ok(mut chosen) => {
                        proposal.security.append(&mut chosen.reported);
                        proposal.suggestions.append(&mut chosen.suggestions);
                        proposal.validation.append(&mut chosen.notes);
                        if chosen.is_empty() {
                            proposal.validation.push(format!(
                                "{}: {}",
                                target.id,
                                if proposal.security.iter().any(|f| f.target == target.id) {
                                    "no security update can move a package"
                                } else {
                                    "no actionable findings to fix"
                                }
                            ));
                            // Policy gates still apply to what stays.
                            if !chosen.baseline.policy_passed {
                                proposal.failures.push(Failure {
                                    target: target.id.clone(),
                                    code: 4,
                                    message: Error::Policy(
                                        "vulnerability threshold exceeded".into(),
                                    )
                                    .to_string(),
                                });
                            }
                            proposal.scans.push(chosen.baseline);
                            continue;
                        }
                        options = chosen.options(&options);
                        security = Some(chosen);
                    }
                    Err(error) => {
                        proposal.failures.push(Failure {
                            target: target.id,
                            code: error.exit_code(),
                            message: error.to_string(),
                        });
                        continue;
                    }
                }
            }
            let (mut options, fallback) = self.precise_fallback(&target, options);
            proposal.validation.extend(fallback);
            // Moving nothing must not become moving everything.
            if options.packages.is_empty()
                && options.precise.is_empty()
                && (selected || precise_requested)
            {
                proposal.validation.push(format!(
                    "{}: skipped; {}",
                    target.id,
                    if selected {
                        "none of the selected packages are declared here"
                    } else {
                        "only a precise update was requested"
                    }
                ));
                continue;
            }
            // A left-out path fails every target whose directory holds it
            // (ADR 0007).
            let dir = target.manifest.parent().unwrap_or(Path::new(""));
            let left_out: Vec<String> = tree
                .under(dir)
                .map(|l| format!("{} ({})", l.path.display(), l.reason))
                .collect();
            if !left_out.is_empty() {
                let error = Error::Invalid(format!(
                    "the target's directory holds paths left out of the stage: {}",
                    left_out.join(", ")
                ));
                proposal.failures.push(Failure {
                    target: target.id.clone(),
                    code: error.exit_code(),
                    message: error.to_string(),
                });
                continue;
            }
            // A fix release that newer advisories affect is aimed past, and
            // the target resolved again, a few times at most.
            let mut rounds = 0;
            let noted = proposal.validation.len();
            loop {
                let restored = stage.clear_beside().and_then(|()| {
                    working_tree::stage(&root, stage.path(), &proposal.inputs, &proposal.layout)
                });
                if restored.is_err() {
                    // A target can leave what staging cannot delete, such as a
                    // read-only directory: stage this one afresh instead.
                    stage = working_tree::Stage::new(&root)?;
                    working_tree::stage(&root, stage.path(), &proposal.inputs, &proposal.layout)?;
                }
                let mut conflict = false;
                let mut aim_past = false;
                let prepared = adapter
                    .availability(stage.path(), &target)
                    .and_then(|config| {
                        // Acceptance edits the staged declarations before the
                        // adapter resolves; suggestions describe the result.
                        let lookup = constraints::Lookup::new(stage.path(), &options, config);
                        let accepted = constraints::accept(
                            adapter,
                            stage.path(),
                            &target,
                            &options.accept,
                            &lookup,
                        )?;
                        let resolve = UpdateOptions {
                            accept: vec![],
                            ..options.clone()
                        };
                        let mut candidate = adapter.prepare(stage.path(), &target, &resolve)?;
                        candidate.validation.splice(0..0, accepted);
                        candidate.suggestions.extend(constraints::suggest(
                            adapter,
                            stage.path(),
                            &target,
                            &lookup,
                        )?);
                        Ok(candidate)
                    })
                    .and_then(|mut candidate| {
                        // A relock can rename a platform, as Pixi lock v7 names
                        // a platform older locks keep under its subdir: compare
                        // the baseline under the candidate's names.
                        let renames = LockPlatform::renames(
                            &LockPlatform::of(
                                &adapter.lock_platforms(&root, &target)?,
                                &candidate.before,
                            ),
                            &LockPlatform::of(
                                &adapter.lock_platforms(stage.path(), &target)?,
                                &candidate.after,
                            ),
                        );
                        for package in &mut candidate.before {
                            LockPlatform::rename(&renames, &mut package.platform);
                        }
                        let mut moved =
                            DependencyChange::between(&candidate.before, &candidate.after);
                        let downgrades = downgrades(&moved);
                        if !downgrades.is_empty() {
                            let named = downgrades.join(", ");
                            if options.allow_downgrades {
                                proposal
                                    .validation
                                    .push(format!("{}: downgrades allowed: {named}", target.id));
                            } else {
                                // A downgrade is no update (ADR 0008): hold the target
                                // back. Its lock stays as it is, so scans and security
                                // outcomes describe that lock.
                                proposal.validation.push(format!(
                                    "{}: held back, no upgrade fix for now: resolving would \
                                 downgrade {named} (--allow-downgrades proposes it)",
                                    target.id,
                                ));
                                proposal
                                    .unresolved
                                    .extend(moved.iter().filter_map(|change| {
                                        let (before, after) =
                                            (change.before.as_ref()?, change.after.as_ref()?);
                                        crate::ecosystem::downgrade(
                                            &after.ecosystem,
                                            &before.version,
                                            &after.version,
                                        )
                                        .then(|| {
                                            Unresolved {
                                        target: target.id.clone(),
                                        package: after.name.clone(),
                                        reference: format!(
                                            "{} {} -> {}",
                                            after.name, before.version, after.version
                                        ),
                                        reason:
                                            "no upgrade fix for now: resolving would downgrade it"
                                                .into(),
                                    }
                                        })
                                    }));
                                proposal.held_back.push(target.id.clone());
                                candidate.after = candidate.before.clone();
                                candidate.files.clear();
                                moved.clear();
                            }
                        }
                        if options.scan {
                            let report = scan::scan_pair(
                                &target.id,
                                if candidate.baseline_available {
                                    Some(&candidate.before)
                                } else {
                                    None
                                },
                                &candidate.after,
                                &options,
                                stage.path(),
                            )?;
                            let passed = report.policy_passed;
                            if let Some(chosen) = &mut security {
                                if rounds < AIM_PAST_ROUNDS
                                    && !options.precise.is_empty()
                                    && chosen.raise(&report, options.security_target)
                                {
                                    aim_past = true;
                                    return Ok(());
                                }
                                let verified = adapter
                                    .declarations(stage.path(), &target)
                                    .and_then(|declarations| {
                                        let graph = adapter.lock_graph(stage.path(), &target)?;
                                        chosen.verify(
                                            &target,
                                            &report,
                                            &candidate.after,
                                            &declarations,
                                            graph.as_ref(),
                                        )
                                    });
                                let (fixes, suggestions) = match verified {
                                    Ok(outcome) => outcome,
                                    Err(error) => {
                                        proposal.scans.push(report);
                                        return Err(error);
                                    }
                                };
                                proposal.security.extend(fixes);
                                candidate.suggestions.extend(suggestions);
                            }
                            proposal.scans.push(report);
                            if !passed {
                                return Err(Error::Policy(
                                    "vulnerability threshold exceeded".into(),
                                ));
                            }
                        }
                        let mut changes = vec![];
                        for path in candidate.files {
                            working_tree::output_path(stage.path(), &path)?;
                            working_tree::output_path(&root, &path)?;
                            let after = fs::read_to_string(stage.path().join(&path))?;
                            let before = if root.join(&path).exists() {
                                Some(fs::read_to_string(root.join(&path))?)
                            } else {
                                None
                            };
                            if before.as_deref() != Some(&after) {
                                let diff = similar::TextDiff::from_lines(
                                    before.as_deref().unwrap_or(""),
                                    &after,
                                )
                                .unified_diff()
                                .header(
                                    &format!("a/{}", path.display()),
                                    &format!("b/{}", path.display()),
                                )
                                .to_string();
                                changes.push(FileChange {
                                    target: target.id.clone(),
                                    path,
                                    before,
                                    after,
                                    diff,
                                });
                            }
                        }
                        // A file two targets share (a pyproject owned by Pixi and
                        // uv) may change the same way in both: that is one change.
                        changes.retain(|c| {
                            !proposal.changes.iter().any(|p| {
                                p.path == c.path && p.before == c.before && p.after == c.after
                            })
                        });
                        if changes
                            .iter()
                            .any(|c| proposal.changes.iter().any(|p| p.path == c.path))
                        {
                            conflict = true;
                            return Err(Error::Invalid(
                                "targets propose overlapping file changes; select one owner".into(),
                            ));
                        }
                        let explained = proposal.dependencies.len();
                        proposal.dependencies.extend(moved);
                        if let Some(chosen) = &security {
                            let untargeted = chosen.untargeted(&proposal.dependencies[explained..]);
                            if !untargeted.is_empty() {
                                proposal.validation.push(format!(
                                    "{}: moved without being targeted: {}",
                                    target.id,
                                    untargeted.join(", ")
                                ));
                            }
                        }
                        proposal.validation.extend(explain(
                            &mut proposal.dependencies[explained..],
                            adapter,
                            &root,
                            stage.path(),
                            &target,
                            &renames,
                        ));
                        proposal.changes.extend(changes);
                        proposal.suggestions.extend(candidate.suggestions);
                        proposal.unresolved.extend(candidate.unresolved);
                        proposal.validation.extend(candidate.validation);
                        Ok(())
                    });
                if let (true, Some(chosen)) = (aim_past, &security) {
                    rounds += 1;
                    options = self.precise_fallback(&target, chosen.options(&requested)).0;
                    // The next round notes again what still holds.
                    proposal.validation.truncate(noted);
                    proposal.validation.push(format!(
                        "{}: newer advisories affect a fix release; aiming past it",
                        target.id
                    ));
                    continue;
                }
                if let Err(error) = prepared {
                    if conflict {
                        return Err(error);
                    }
                    proposal.failures.push(Failure {
                        target: target.id,
                        code: error.exit_code(),
                        message: error.to_string(),
                    });
                }
                break;
            }
        }
        Ok(proposal)
    }
}
mod transaction;
pub use transaction::{apply, recover};

/// The GitHub Actions adapter: remote `uses:` references in workflow files.
pub mod actions;
/// Repository configuration in `depsmith.toml`.
pub mod config;

/// The dependency changes that move a package to an older version, as
/// `NAME OLD -> NEW` (ADR 0008).
fn downgrades(changes: &[DependencyChange]) -> Vec<String> {
    changes
        .iter()
        .filter_map(|change| {
            let (before, after) = (change.before.as_ref()?, change.after.as_ref()?);
            ecosystem::downgrade(&after.ecosystem, &before.version, &after.version)
                .then(|| format!("{} {} -> {}", after.name, before.version, after.version))
        })
        .collect()
}

/// Name the introducers of each of `changes`, from the candidate's lock
/// graph in `stage` and the baseline's in `root` (empty when the backend
/// cannot read that lock), its platforms under their new names in `renames`.
/// Explaining is advisory: a graph or declarations that cannot be read leave
/// the changes as they are and return why, for the proposal's validation
/// notes.
fn explain(
    changes: &mut [DependencyChange],
    adapter: &dyn Adapter,
    root: &Path,
    stage: &Path,
    target: &Target,
    renames: &BTreeMap<String, String>,
) -> Option<String> {
    let mut read = || -> Result<()> {
        let Some(after) = adapter.lock_graph(stage, target)? else {
            return Ok(());
        };
        let mut before = if adapter.lock_unreadable(root, target)? {
            Default::default()
        } else {
            adapter.lock_graph(root, target)?.unwrap_or_default()
        };
        for node in &mut before.nodes {
            LockPlatform::rename(renames, &mut node.platform);
        }
        // Declarations of both sides, so a removed declaration still
        // explains what it pulled in.
        let mut declared = adapter.declarations(stage, target)?;
        if root.join(&target.manifest).exists() {
            declared.extend(adapter.declarations(root, target)?);
        }
        let mut roots: Vec<(String, String)> = vec![];
        for declaration in declared {
            let pair = (declaration.ecosystem, declaration.package);
            if !roots.contains(&pair) {
                roots.push(pair);
            }
        }
        graph::explain(changes, &before, &after, &roots);
        Ok(())
    };
    read().err().map(|error| {
        format!(
            "{}: dependency changes are not explained: {error}",
            target.id
        )
    })
}

/// Report adapter capabilities and whether each native tool is available and
/// a tested version, for troubleshooting an installation. Uses the default
/// adapters; see [`Engine::doctor`].
pub fn doctor(root: &Path, options: &UpdateOptions) -> serde_json::Value {
    Engine::default().doctor(root, options)
}

impl Engine {
    /// Report this engine's adapter specs and, for every native tool they or
    /// the scanner declare, whether it is available and a tested version.
    /// Tool paths come from [`UpdateOptions::tool`], then `PATH`, then the
    /// installs `depsmith init` recorded for the repository at `root`.
    pub fn doctor(&self, root: &Path, options: &UpdateOptions) -> serde_json::Value {
        let specs = self.specs();
        let mut seen = std::collections::BTreeSet::new();
        let tools: Vec<_> = specs
            .iter()
            .flat_map(|spec| spec.tools.iter().cloned())
            .chain([scan::scanner_tool()])
            .filter(|tool| seen.insert(tool.name.clone()))
            .map(|tool| tool_report(&tool, options, root))
            .collect();
        serde_json::json!({"schema_version": 1, "tools": tools, "adapters": specs})
    }

    /// The native tools `targets` need (and the scanner when `options.scan`),
    /// once each, in adapter order.
    fn needed_tools(&self, targets: &[Target], options: &UpdateOptions) -> Vec<adapter::ToolSpec> {
        let mut seen = std::collections::BTreeSet::new();
        targets
            .iter()
            .flat_map(|t| self.spec(t).tools.clone())
            .chain(options.scan.then(scan::scanner_tool))
            .filter(|tool| seen.insert(tool.name.clone()))
            .collect()
    }

    /// The tools `targets` under `root` need (and the scanner when
    /// `options.scan`) that `depsmith init` should install: neither
    /// configured nor on `PATH`, and not a verified install recorded for
    /// `root` (absent, or changed, outdated or unrecorded in the tool cache).
    pub fn missing_tools(
        &self,
        root: &Path,
        targets: &[Target],
        options: &UpdateOptions,
    ) -> Vec<adapter::ToolSpec> {
        self.needed_tools(targets, options)
            .into_iter()
            .filter(|tool| {
                matches!(
                    locate(tool, options, root).1,
                    ToolSource::Missing | ToolSource::Untrusted(_)
                )
            })
            .collect()
    }

    /// The tool named `name` as some adapter (or the scanner) declares it.
    fn known_tool(&self, name: &str) -> Option<adapter::ToolSpec> {
        self.specs()
            .into_iter()
            .flat_map(|spec| spec.tools)
            .chain([scan::scanner_tool()])
            .find(|tool| tool.name == name)
    }

    /// Executables of every known tool that can run now (configured, on
    /// `PATH`, or a verified install recorded for `root`), for setup steps
    /// that use another tool.
    fn companions(
        &self,
        options: &UpdateOptions,
        root: &Path,
    ) -> std::collections::BTreeMap<String, String> {
        self.specs()
            .into_iter()
            .flat_map(|spec| spec.tools)
            .chain([scan::scanner_tool()])
            .filter_map(|tool| match locate(&tool, options, root) {
                (program, ToolSource::Configured | ToolSource::Path | ToolSource::Downloaded) => {
                    Some((tool.name, program))
                }
                _ => None,
            })
            .collect()
    }

    /// Point `options` at the verified installs recorded for `root` of the
    /// tools `targets` need; returns a note for each install that is no
    /// longer trusted, which is not used.
    fn use_cached_tools(
        &self,
        root: &Path,
        targets: &[Target],
        options: &mut UpdateOptions,
    ) -> Vec<String> {
        let mut notes = vec![];
        for tool in self.needed_tools(targets, options) {
            match locate(&tool, options, root) {
                (program, ToolSource::Downloaded) => {
                    if let Some(download) = provision::host_download(&tool) {
                        let env = provision::runtime_env(download, Path::new(&program));
                        options.tool_envs.insert(tool.name.clone(), env);
                    }
                    options.tools.insert(tool.name.clone(), program);
                }
                (_, ToolSource::Untrusted(reason)) => notes.push(format!(
                    "{reason}; not used: run `depsmith init` to install {} again",
                    tool.name
                )),
                _ => {}
            }
        }
        notes
    }

    /// Check the native tools the `selected` targets under `root` use (all
    /// discovered targets when empty; the scanner too when `options.scan`),
    /// and reinstall each one that has a pinned download for this host when
    /// it is missing, no longer the recorded install, or fails to run, if
    /// `consent` accepts it. `consent` is asked with the tool and why it is
    /// offered. Nothing is downloaded without consent; installs are recorded
    /// (with their sha256) in the repository's `.depsmith` directory, which
    /// ignores itself in Git. A failed install is reported and does not stop
    /// the others.
    ///
    /// Returns a report with the `targets`, a `doctor`-style entry per used
    /// tool (with the targets using it), the tools `installed`, the installs
    /// that `failed` (with the error), the tools still `missing`
    /// (unavailable), the specs of the targets' `adapters`, and `warnings`
    /// for targets that declare depsmith itself, directly or in a local
    /// project they install.
    ///
    /// # Errors
    ///
    /// Returns an error when `root` cannot be read, a selected target is
    /// unknown, there is no tool cache directory, or `consent` fails.
    pub fn init(
        &self,
        root: &Path,
        selected: &[String],
        options: &UpdateOptions,
        consent: &mut dyn FnMut(&adapter::ToolSpec, &str) -> Result<bool>,
    ) -> Result<serde_json::Value> {
        options.validate()?;
        let found = self.discover(root)?;
        let targets: Vec<Target> = if selected.is_empty() {
            found
        } else {
            selected
                .iter()
                .map(|id| {
                    found
                        .iter()
                        .find(|t| &t.id == id)
                        .cloned()
                        .ok_or_else(|| Error::Invalid(format!("unknown target: {id}")))
                })
                .collect::<Result<_>>()?
        };
        let tools = self.needed_tools(&targets, options);
        let mut installed = vec![];
        let mut failed = vec![];
        for tool in &tools {
            let reason = match locate(tool, options, root).1 {
                ToolSource::Missing => Some("not installed".to_owned()),
                ToolSource::Untrusted(reason) => Some(reason),
                // A recorded install whose tree changed, or that no longer
                // runs, is offered again.
                ToolSource::Downloaded => provision::verify_tree(root, tool).or_else(|| {
                    let report = tool_report(tool, options, root);
                    (report["available"] != true).then(|| {
                        format!(
                            "the installed {} does not run: {}",
                            tool.name,
                            report["error"].as_str().unwrap_or("unknown error")
                        )
                    })
                }),
                ToolSource::Configured | ToolSource::Path => None,
            };
            let Some(reason) = reason else {
                continue;
            };
            if provision::host_download(tool).is_none() || !consent(tool, &reason)? {
                continue;
            }
            let cache = provision::cache_dir().ok_or_else(|| {
                Error::Invalid("no tool cache directory; set DEPSMITH_TOOLS_DIR".into())
            })?;
            // A Python tool is installed with uv: offer uv first if missing.
            let needs_uv = matches!(
                provision::host_download(tool).and_then(|d| d.setup.as_ref()),
                Some(provision::Setup::UvVenv { .. })
            );
            let mut companions = if needs_uv {
                self.companions(options, root)
            } else {
                std::collections::BTreeMap::new()
            };
            if needs_uv && !companions.contains_key("uv") {
                if let Some(uv) = self.known_tool("uv") {
                    let reason = format!("needed to install {}", tool.name);
                    if provision::host_download(&uv).is_some() && consent(&uv, &reason)? {
                        match provision::reinstall(root, &uv, &cache, options.timeout_seconds) {
                            Ok(path) => {
                                companions.insert("uv".into(), path.to_string_lossy().into());
                                installed.push(uv.name.clone());
                            }
                            Err(error) => failed.push(
                                serde_json::json!({"tool": uv.name, "error": error.to_string()}),
                            ),
                        }
                    }
                }
            }
            match provision::reinstall_with(
                root,
                tool,
                &cache,
                options.timeout_seconds,
                &companions,
            ) {
                Ok(_) => installed.push(tool.name.clone()),
                Err(error) => {
                    failed.push(serde_json::json!({"tool": tool.name, "error": error.to_string()}))
                }
            }
        }
        let mut missing = vec![];
        let reports: Vec<_> = tools
            .iter()
            .map(|tool| {
                let mut report = tool_report(tool, options, root);
                if report["available"] != true {
                    missing.push(tool.name.clone());
                }
                let used_by: Vec<&str> = targets
                    .iter()
                    .filter(|t| self.spec(t).tools.iter().any(|u| u.name == tool.name))
                    .map(|t| t.id.as_str())
                    .collect();
                report["used_by"] = serde_json::json!(used_by);
                report
            })
            .collect();
        let ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
        let mut adapters: Vec<&adapter::AdapterSpec> = vec![];
        for target in &targets {
            let spec = self.spec(target);
            if !adapters.iter().any(|a| a.manager == spec.manager) {
                adapters.push(spec);
            }
        }
        // depsmith declared by the project itself is resolved with the
        // project, where its constraints (such as a cutoff) can fail the
        // whole solve; it belongs in a tool environment instead.
        let declares_depsmith = |declarations: &[constraints::Declaration]| {
            declarations
                .iter()
                .any(|d| d.package.eq_ignore_ascii_case("depsmith"))
        };
        let remedy = "remove it and install depsmith as a tool (`uv tool install depsmith`, or run it with `uvx depsmith`)";
        let mut warnings: Vec<String> = vec![];
        for target in &targets {
            let adapter = self.adapter(target);
            if adapter
                .declarations(root, target)
                .is_ok_and(|d| declares_depsmith(&d))
            {
                warnings.push(format!(
                    "{} declares depsmith as a project dependency; {remedy}",
                    target.id
                ));
            }
            for project in adapter.local_projects(root, target).unwrap_or_default() {
                let declared = fs::read_to_string(root.join(&project))
                    .ok()
                    .and_then(|text| pyproject::declarations(&text, &project, &[]).ok())
                    .is_some_and(|d| declares_depsmith(&d));
                if declared {
                    warnings.push(format!(
                        "{} installs {}, which declares depsmith as a dependency; {remedy}",
                        target.id,
                        // Spelled like target ids on every platform.
                        project.to_string_lossy().replace('\\', "/")
                    ));
                }
            }
        }
        Ok(
            serde_json::json!({"schema_version": 1, "targets": ids, "tools": reports,
            "installed": installed, "failed": failed, "missing": missing,
            "adapters": adapters, "warnings": warnings}),
        )
    }

    /// Scan the current locks of the `selected` targets under `root` without
    /// preparing an update; see [`scan_existing`].
    ///
    /// # Errors
    ///
    /// As for [`scan_existing`].
    pub fn scan_existing(
        &self,
        root: &Path,
        selected: &[String],
        options: &UpdateOptions,
    ) -> Result<Vec<scan::ScanReport>> {
        options.validate()?;
        if selected.is_empty() {
            return Err(Error::Invalid("select targets for scanning".into()));
        }
        let targets = self.discover(root)?;
        let mut inventories = vec![];
        for id in selected {
            let target = targets
                .iter()
                .find(|t| &t.id == id)
                .ok_or_else(|| Error::Invalid(format!("unknown target: {id}")))?;
            inventories.push((id, self.adapter(target).inventory(root, target)?));
        }
        let mut options = options.clone();
        options.scan = true;
        // A scan needs the scanner: say why a cached copy is not used.
        if let Some(note) = self.use_cached_tools(root, &[], &mut options).pop() {
            return Err(Error::Invalid(note));
        }
        let mut reports = vec![];
        for (id, packages) in inventories {
            reports.push(scan::scan_pair(id, None, &packages, &options, root)?);
        }
        Ok(reports)
    }
}

fn tool_report(
    tool: &adapter::ToolSpec,
    options: &UpdateOptions,
    root: &Path,
) -> serde_json::Value {
    let (program, source) = locate(tool, options, root);
    let downloadable = provision::host_download(tool).is_some();
    let untrusted = match &source {
        ToolSource::Untrusted(reason) => Some(reason.clone()),
        _ => None,
    };
    let name = &tool.name;
    let tested = &tool.tested_versions;
    let tested_refs: Vec<&str> = tested.iter().map(String::as_str).collect();
    let env = match (&source, provision::host_download(tool)) {
        (ToolSource::Downloaded, Some(download)) => {
            provision::runtime_env(download, Path::new(&program))
        }
        _ => vec![],
    };
    let result = process::run_env(
        &program,
        &["--version".into()],
        Path::new("."),
        options.timeout_seconds,
        &env,
    );
    match result {
        Ok(output) => {
            let (status, version) = adapter::tool_status(&output, &tested_refs);
            serde_json::json!({"tool": name, "program": program, "available": true,
                "status": status, "version": version, "tested_versions": tested,
                "source": source.label(), "downloadable": downloadable, "untrusted": untrusted,
                "downloads": tool.downloads})
        }
        Err(error) => serde_json::json!({"tool": name, "program": program, "available": false,
            "status": "unavailable", "error": error.to_string(), "tested_versions": tested,
            "source": source.label(), "downloadable": downloadable, "untrusted": untrusted,
                "downloads": tool.downloads}),
    }
}

/// Whether `program` names an executable file: a path, or a name found on
/// `PATH` (with `PATHEXT` extensions on Windows).
fn on_path(program: &str) -> bool {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return path.is_file();
    }
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
            .split(';')
            .map(str::to_owned)
            .chain([String::new()])
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            extensions
                .iter()
                .any(|e| dir.join(format!("{program}{e}")).is_file())
        })
    })
}

/// Where the executable run for a tool comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolSource {
    /// A tool path option names it.
    Configured,
    /// The default executable is on `PATH`.
    Path,
    /// The verified install `depsmith init` recorded for the repository.
    Downloaded,
    /// A tool cache entry the repository cannot trust, and why.
    Untrusted(String),
    /// Nowhere: the default executable is absent.
    Missing,
}

impl ToolSource {
    fn label(&self) -> &'static str {
        match self {
            Self::Configured => "configured",
            Self::Path => "path",
            Self::Downloaded => "downloaded",
            Self::Untrusted(_) => "untrusted",
            Self::Missing => "missing",
        }
    }
}

/// The executable to run for `tool` in the repository at `root` and where
/// it comes from. A configured path is used as given, even when it does not
/// exist: the user chose it. A tool cache entry is used only while it is
/// the unchanged install recorded for `root`.
fn locate(tool: &adapter::ToolSpec, options: &UpdateOptions, root: &Path) -> (String, ToolSource) {
    let program = options.tool(&tool.name);
    if program != tool.default {
        return (program, ToolSource::Configured);
    }
    if on_path(&program) {
        return (program, ToolSource::Path);
    }
    let Some(cache) = provision::cache_dir() else {
        return (program, ToolSource::Missing);
    };
    match provision::trust(root, tool, &cache) {
        provision::Trust::Verified(path) => {
            (path.to_string_lossy().into_owned(), ToolSource::Downloaded)
        }
        provision::Trust::Untrusted(reason) => (program, ToolSource::Untrusted(reason)),
        provision::Trust::Unrecorded => (
            program,
            ToolSource::Untrusted(format!(
                "{} is in the tool cache but was not installed by `depsmith init` for this repository",
                tool.name
            )),
        ),
        provision::Trust::Absent => (program, ToolSource::Missing),
    }
}

/// Check the native tools the targets under `root` use and install the
/// missing ones `consent` accepts, with the default adapters; see
/// [`Engine::init`].
///
/// # Errors
///
/// As for [`Engine::init`].
pub fn init(
    root: &Path,
    selected: &[String],
    options: &UpdateOptions,
    consent: &mut dyn FnMut(&adapter::ToolSpec, &str) -> Result<bool>,
) -> Result<serde_json::Value> {
    Engine::default().init(root, selected, options, consent)
}

/// Scan the current locks of the `selected` targets under `root` without
/// preparing an update, with the default adapters. There is no baseline to
/// compare against, so every report is `candidate-only`.
///
/// # Errors
///
/// Returns [`Error::Invalid`] for invalid options, no or unknown targets, or a
/// target without a lock to scan, and scanner errors as described for
/// [`scan::scan_pair`].
pub fn scan_existing(
    root: &Path,
    selected: &[String],
    options: &UpdateOptions,
) -> Result<Vec<scan::ScanReport>> {
    Engine::default().scan_existing(root, selected, options)
}
