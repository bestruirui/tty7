use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use gix::bstr::{BString, ByteSlice};
use gix::diff::blob::{ResourceKind, pipeline::Mode};
use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
use tty7_proto::v1::{GitLineChanges, GitState};

fn discover(cwd: &Path) -> io::Result<Option<gix::Repository>> {
    let cwd = match cwd.canonicalize() {
        Ok(cwd) => cwd,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let repo = match gix::ThreadSafeRepository::discover_opts(
        &cwd,
        gix::discover::upwards::Options::default().apply_environment(),
        |options, _| options.strict_config(true),
    ) {
        Ok(repo) => repo.to_thread_local(),
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(io::Error::other(error)),
    };
    if repo.workdir().is_none() || cwd.starts_with(repo.git_dir().canonicalize()?) {
        return Ok(None);
    }
    Ok(Some(repo))
}

pub fn query(cwd: &Path) -> io::Result<Option<GitState>> {
    let Some(repo) = discover(cwd)? else {
        return Ok(None);
    };
    let repo = repo.with_object_memory();
    let main = repo.main_repo().map_err(io::Error::other)?;
    let root = repo
        .workdir()
        .expect("discovery requires a worktree")
        .canonicalize()?;
    let home = main.workdir().unwrap_or(main.git_dir()).canonicalize()?;
    let head = repo.head().map_err(io::Error::other)?;
    let branch = match head.referent_name() {
        Some(name) => name.shorten().to_string(),
        None => repo
            .head_id()
            .and_then(|id| id.shorten())
            .map_err(io::Error::other)?
            .to_string(),
    };
    let counts = if head.is_unborn() {
        None
    } else {
        match line_counts(&repo) {
            Ok(counts) => Some(counts),
            Err(error) => {
                log::debug!(
                    "could not read repository changes at {}: {error}",
                    root.display()
                );
                None
            }
        }
    };
    Ok(Some(GitState {
        worktree_root: Some(
            tty7_common::path_spelling::local_spelling_buf(root)
                .to_string_lossy()
                .into_owned(),
        ),
        repo_root: Some(
            tty7_common::path_spelling::local_spelling_buf(home)
                .to_string_lossy()
                .into_owned(),
        ),
        branch: Some(branch),
        line_changes: counts.map(|(added, removed)| GitLineChanges { added, removed }),
    }))
}

fn line_counts(repo: &gix::Repository) -> gix::Result<(u32, u32)> {
    use gix::error::ResultExt;
    use gix::index::entry::{Flags, Mode as EntryMode};
    use gix::object::tree::EntryKind;
    use gix::status::index_worktree::Item;
    use gix::status::tree_index::TrackRenames;
    use gix::worktree::stack::state::attributes::Source;

    let index = repo.index_or_empty()?;
    let mut final_index = gix::index::State::clone(&index);
    let attrs = repo.attributes_only(&index, Source::WorktreeThenIdMapping)?;
    let mut filter = gix::filter::Pipeline::new(repo, attrs.detach())?;
    let mut changes = BTreeMap::new();
    let mut dirty_submodules = BTreeSet::<BString>::new();
    for item in repo
        .status(gix::progress::Discard)?
        .index(index.clone().into())
        .untracked_files(gix::status::UntrackedFiles::None)
        .into_index_worktree_iter(Vec::new())?
    {
        let Item::Modification {
            entry,
            rela_path,
            status,
            ..
        } = item?
        else {
            continue;
        };
        if matches!(status, EntryStatus::NeedsUpdate(_)) {
            continue;
        }
        let content = if matches!(status, EntryStatus::Change(Change::Removed)) {
            None
        } else {
            filter.worktree_file_to_object(rela_path.as_bstr(), &index)?
        };
        if let EntryStatus::Change(Change::SubmoduleModification(status)) = status
            && status
                .changes
                .as_ref()
                .is_some_and(|changes| !changes.is_empty())
        {
            dirty_submodules.insert(rela_path.clone());
        }
        changes.insert(
            rela_path,
            content.map(|(id, kind, _)| {
                let mode = if entry.mode == EntryMode::SYMLINK && kind == EntryKind::Blob {
                    entry.mode
                } else {
                    kind.into()
                };
                (id, mode)
            }),
        );
    }
    final_index.remove_entries(|_, path, _| changes.contains_key(path));
    for (path, entry) in changes {
        if let Some((id, mode)) = entry {
            final_index.dangerously_push_entry(
                Default::default(),
                id,
                Flags::empty(),
                mode,
                path.as_bstr(),
            );
        }
    }
    final_index.sort_entries();

    let attrs = repo.attributes_only(&index, Source::WorktreeThenIdMapping)?;
    let mut cache =
        gix::diff::resource_cache(repo, Mode::ToGit, attrs.detach(), Default::default())?;
    let (rewrites, configured) = gix::diff::new_rewrites(&repo.config_snapshot(), false)?;
    let renames = match (rewrites, configured) {
        (Some(rewrites), _) => TrackRenames::Given(rewrites),
        (None, true) => TrackRenames::Disabled,
        (None, false) => TrackRenames::Given(Default::default()),
    };
    let mut added = 0u32;
    let mut removed = 0u32;
    repo.tree_index_status(
        &repo.head_tree_id()?,
        &final_index,
        None,
        renames,
        |change, _, _| {
            let old = change.lhs_fields();
            let new = change.rhs_fields();
            let path = change.location();
            if old.is_some_and(|(_, _, mode, _)| mode == EntryMode::COMMIT)
                || new.is_some_and(|(_, _, mode, _)| mode == EntryMode::COMMIT)
            {
                added += u32::from(new.is_some());
                removed += u32::from(old.is_some());
                dirty_submodules.remove(path);
                return Ok(std::ops::ControlFlow::Continue(()));
            }
            cache
                .set_resource(
                    old.map(|(_, _, _, id)| id.to_owned()),
                    old.and_then(|(_, _, mode, _)| mode.to_tree_entry_mode())
                        .map_or(EntryKind::Blob, |m| m.kind()),
                    old.map_or(path, |(path, _, _, _)| path),
                    ResourceKind::OldOrSource,
                    &repo.objects,
                )
                .or_error()?;
            cache
                .set_resource(
                    new.map(|(_, _, _, id)| id.to_owned()),
                    new.and_then(|(_, _, mode, _)| mode.to_tree_entry_mode())
                        .map_or(EntryKind::Blob, |m| m.kind()),
                    path,
                    ResourceKind::NewOrDestination,
                    &repo.objects,
                )
                .or_error()?;
            let prepared = cache.prepare_diff().or_error()?;
            if let gix::diff::blob::platform::prepare_diff::Operation::InternalDiff {
                algorithm,
                ..
            } = prepared.operation
            {
                let input = gix::diff::blob::InternedInput::new(
                    prepared.old.data.as_slice().unwrap_or_default(),
                    prepared.new.data.as_slice().unwrap_or_default(),
                );
                let diff = gix::diff::blob::diff_with_slider_heuristics(algorithm, &input);
                added += diff.count_additions();
                removed += diff.count_removals();
            }
            cache.clear_resource_cache();
            Ok(std::ops::ControlFlow::Continue(()))
        },
    )?;
    Ok((
        added + dirty_submodules.len() as u32,
        removed + dirty_submodules.len() as u32,
    ))
}
