//! Update only profiles attested by durable Bkpr ownership records.
use super::*;

const HARNESSES: [HarnessKind; 6] = [
    HarnessKind::Claude,
    HarnessKind::Codex,
    HarnessKind::Omp,
    HarnessKind::Pi,
    HarnessKind::Opencode,
    HarnessKind::Agy,
];

#[derive(Default, Serialize)]
struct BulkReport {
    reports: Vec<Report>,
    errors: Vec<String>,
}

/// Update every recorded profile under the current account's integration data root.
pub(super) fn run(json: bool) -> Result<i32> {
    let mut result = BulkReport::default();
    match paths() {
        Ok(paths) => {
            for kind in HARNESSES {
                let root = paths.data.join(kind.as_str());
                if let Err(error) = update_harness(&paths, kind, &root, &mut result.reports) {
                    result.reports.push(error_report(kind, root, &error));
                }
            }
        }
        Err(error) => result.errors.push(format!("{error:#}")),
    }
    let failed = !result.errors.is_empty() || result.reports.iter().any(Report::failed);
    if json {
        println!("{}", serde_json::to_string(&result)?);
    } else if result.reports.is_empty() && result.errors.is_empty() {
        println!("No Bkpr-owned installation profiles found.");
    } else {
        for report in &result.reports {
            print_report(report, false, true)?;
        }
        for error in &result.errors {
            eprintln!("{error}");
        }
    }
    Ok(i32::from(failed))
}

fn error_report(kind: HarnessKind, path: PathBuf, error: &anyhow::Error) -> Report {
    let mut report = Report::new(kind, path);
    mark_failed(&mut report, error);
    report
}

fn mark_failed(report: &mut Report, error: &anyhow::Error) {
    report.status = "error";
    report.changes.clear();
    report.notes.push(format!("{error:#}"));
}

fn update_harness(
    paths: &Paths,
    kind: HarnessKind,
    root: &Path,
    reports: &mut Vec<Report>,
) -> Result<()> {
    let profiles = root.join(bkpr_protocol::integration::INTEGRATION_PROFILES_DIR);
    safe_path(&profiles)?;
    if !profiles.try_exists()? {
        return Ok(());
    }
    let _lease = install_lease(root)?;
    safe_path(&profiles)?;
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&profiles)
        .with_context(|| format!("scan owned integration profiles in {}", profiles.display()))?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                reports.push(error_report(kind, profiles.clone(), &error.into()));
                continue;
            }
        };
        match entry.file_type() {
            Ok(ty) if ty.is_dir() => candidates.push(
                entry
                    .path()
                    .join(bkpr_protocol::integration::INTEGRATION_MANIFEST_FILE),
            ),
            Ok(ty) if ty.is_symlink() => {
                let path = entry.path();
                let error =
                    anyhow::anyhow!("refusing symlink integration profile {}", path.display());
                reports.push(error_report(kind, path, &error));
            }
            Ok(_) => {}
            Err(error) => reports.push(error_report(kind, entry.path(), &error.into())),
        }
    }
    candidates.sort_unstable();
    let mut last_commit = None;
    for manifest in candidates {
        let mut report = Report::new(kind, manifest);
        match update_profile(paths, &mut report) {
            Ok(None) => continue,
            Ok(Some(true)) => last_commit = Some(reports.len()),
            Ok(Some(false)) => {}
            Err(error) => mark_failed(&mut report, &error),
        }
        reports.push(report);
    }
    if let Some(index) = last_commit {
        collect_bundles(paths, Mode::Update, &mut reports[index]);
    }
    Ok(())
}

// None means neither a manifest nor a pending journal was present.
fn update_profile(paths: &Paths, report: &mut Report) -> Result<Option<bool>> {
    let kind = report.harness;
    let ownership = Ownership::read(&report.installation, kind)?;
    let Some(owner) = ownership.latest() else {
        return Ok(None);
    };
    let mut files: Vec<_> = owner
        .files
        .iter()
        .map(|file| file.path.as_path())
        .chain(owner.entries.iter().map(|entry| entry.file.as_path()))
        .chain(owner.omp_legacy_mcp.as_deref())
        .collect();
    files.sort_unstable();
    files.dedup();
    report.native_paths = files.iter().map(|file| file.to_path_buf()).collect();
    for file in &files {
        safe_path(file)?;
    }
    let definition = if kind == HarnessKind::Omp {
        // Scope validation guarantees this is Omp's one native discovery file.
        owned_definition(paths, kind, &[owner.files[0].path.as_path()])?
    } else {
        owned_definition(paths, kind, &files)?
    };
    ensure!(
        location(paths, &definition)? == report.installation,
        "current native configuration no longer addresses this ownership record"
    );
    for owner in ownership
        .previous
        .iter()
        .chain(ownership.pending.iter().flat_map(|journal| &journal.owners))
    {
        validate_slots(owner, &definition)?;
    }
    maintain(paths, definition, Mode::Update, ownership, None, report).map(Some)
}

fn owned_definition(paths: &Paths, kind: HarnessKind, files: &[&Path]) -> Result<Definition> {
    match (kind, files) {
        (HarnessKind::Claude, [first, second]) => {
            let (settings, global) = if first
                .file_name()
                .is_some_and(|name| name == "settings.json")
            {
                (first, second)
            } else {
                (second, first)
            };
            claude::owned_definition(paths, settings, global)
        }
        (HarnessKind::Codex, [file]) => codex::owned_definition(paths, file),
        (HarnessKind::Omp | HarnessKind::Pi, [file]) => {
            let agent = file
                .parent()
                .and_then(Path::parent)
                .context("invalid native extension discovery path")?;
            ensure!(
                *file == agent.join("extensions/bkpr.ts"),
                "unrecognized native extension discovery path"
            );
            if kind == HarnessKind::Omp {
                omp::definition_at(paths, agent, &[], true)
            } else {
                pi::definition_at(paths, agent)
            }
        }
        (HarnessKind::Opencode, [cli, server]) => opencode::owned_definition(paths, cli, server),
        (HarnessKind::Agy, [file]) => agy::owned_definition(paths, file),
        _ => bail!("unrecognized owned native configuration paths"),
    }
}

fn validate_slots(owner: &Manifest, definition: &Definition) -> Result<()> {
    // Bulk updates have no user-supplied profile to bound the old slots. Refuse
    // unknown slots rather than letting the planner retire them as old values.
    let entries_known = owner.kind == HarnessKind::Omp // validated by record/journal
        || owner.entries.iter().all(|old| {
            definition.entries.iter().any(|entry| {
                old.id == entry.id
                    && old.file == entry.file
                    && old.format == entry.format
                    && old.keys == entry.keys
                    && old.array == entry.array
                    && old.marker == entry.marker
                    && !old.legacy_default
            }) || (owner.kind == HarnessKind::Claude
                && old.legacy_default
                && definition.entries.iter().any(|entry| {
                    old.file == entry.file
                        && entry.keys.first().is_some_and(|key| key == "hooks")
                })) // exact approval format and value checked by plan
        });
    ensure!(
        entries_known
            && owner.files.iter().all(|old| definition
                .files
                .iter()
                .any(|file| old.id == file.id && old.path == file.path)),
        "ownership record names unsupported native settings or files"
    );
    Ok(())
}
