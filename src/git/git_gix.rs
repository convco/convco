use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    convert::Infallible,
};

use bstr::ByteSlice;
use gix::{
    object::tree::diff::Action, traverse::commit::ParentIds,
    worktree::stack::state::attributes::Source, Pathspec,
};
use jiff::{
    tz::{Offset, TimeZone},
    Timestamp,
};

use super::{Commit, CommitTrait, Repo, RevWalkIter, RevWalkOptions};
use crate::{error::ConvcoError, VersionScheme, VersionTag};

impl CommitTrait for gix::Commit<'_> {
    type ObjectId = gix::ObjectId;

    fn short_id(&self) -> String {
        self.short_id().unwrap().to_string()
    }

    fn commit_message(&self) -> Result<Cow<'_, str>, ConvcoError> {
        Ok(self.message_raw()?.to_str_lossy())
    }

    fn id(&self) -> String {
        self.id.to_string()
    }

    fn oid(&self) -> Self::ObjectId {
        self.id
    }

    fn commit_time(&self) -> Result<jiff::ZonedDateTime, ConvcoError> {
        let time = self.time()?;
        let unix_time = time.seconds;
        let offset = time.offset;
        let timestamp = Timestamp::from_second(unix_time)?;
        let tz = TimeZone::fixed(Offset::from_seconds(offset)?);

        Ok(timestamp.to_zoned_datetime(tz))
    }
}

impl<'repo> Repo<'repo> for gix::Repository {
    type CommitTrait = gix::Commit<'repo>;

    fn open() -> Result<Self, ConvcoError> {
        Ok(gix::discover(".")?)
    }

    fn url(&self, remote: &str) -> Result<Option<String>, ConvcoError> {
        match self.find_remote(remote) {
            Ok(remote) => Ok(remote
                .url(gix::remote::Direction::Fetch)
                .map(ToString::to_string)),
            Err(gix::remote::find::existing::Error::NotFound { .. }) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn find_last_version(
        &'repo self,
        commit: &Self::CommitTrait,
        ignore_prereleases: bool,
        versions: &[(VersionTag, Self::CommitTrait)],
    ) -> Result<Option<(VersionTag, Self::CommitTrait)>, ConvcoError> {
        let tips = [commit.id];
        let platform = self
            .rev_walk(tips)
            .sorting(gix::revision::walk::Sorting::BreadthFirst);
        let reachable = platform
            .all()?
            .flatten()
            .map(|info| info.id)
            .collect::<HashSet<_>>();

        Ok(versions
            .iter()
            .filter(|(version, _)| !ignore_prereleases || !version.is_prerelease())
            .find(|(_, commit)| reachable.contains(&commit.id))
            .map(|(version, commit)| (version.clone(), commit.clone())))
    }

    fn revwalk(
        &'repo self,
        options: RevWalkOptions<'repo, Self::CommitTrait>,
    ) -> Result<RevWalkIter<'repo, Self::CommitTrait>, ConvcoError> {
        let commit = options.to_rev.id;
        // `with_hidden` relies on commit times and misses ancestors if those are equal or skewed.
        let hidden = self
            .rev_walk(options.from_rev.iter().map(|from| from.id))
            .all()?
            .flatten()
            .map(|info| info.id)
            .collect::<HashSet<_>>();
        let tips = (!hidden.contains(&commit)).then_some(commit);
        let mut platform = self
            .rev_walk(tips)
            .sorting(gix::revision::walk::Sorting::ByCommitTime(
                gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
            ));
        if options.first_parent {
            platform = platform.first_parent_only();
        }
        let paths = options.paths;
        let walk = platform
            .selected(move |oid| !hidden.contains(oid))?
            .flatten();
        // Following only first parents gives a single line of history, which is already in order.
        let walk: Box<dyn Iterator<Item = _>> = if options.first_parent {
            Box::new(walk)
        } else {
            Box::new(newest_first(commit, walk).into_iter())
        };
        let mut revwalk: Box<dyn Iterator<Item = _>> = Box::new(walk.flat_map(move |info| {
            let commit = info.object().ok()?;
            Some((info, commit))
        }));
        if options.no_merge_commits {
            // Not `info.parent_ids`, which only has the first parent when following first parents.
            revwalk = Box::new(revwalk.filter(|(_, commit)| commit.parent_ids().count() <= 1));
        }
        if !paths.is_empty() {
            let mut pathspec = self
                .pathspec(
                    true,
                    paths.into_iter().map(bstr::BString::from),
                    true,
                    &self.index().unwrap(),
                    Source::IdMapping,
                )
                .unwrap();
            revwalk = Box::new(revwalk.filter(move |(info, commit)| {
                self.commit_changes_path(commit, &info.parent_ids, &mut pathspec)
            }));
        }
        let revwalk: Box<dyn Iterator<Item = _>> = if options.no_revert_commits {
            Box::new(revwalk.filter_map(move |(_, commit)| {
                let msg = commit.message_raw().ok()?.to_str().ok()?;

                if msg.starts_with("Revert \"") {
                    return None;
                }

                Some(match options.parser.parse(msg) {
                    Ok(conventional_commit) => Ok(Commit {
                        conventional_commit,
                        commit,
                    }),
                    Err(e) => Err((e.into(), commit)),
                })
            }))
        } else {
            Box::new(revwalk.filter_map(move |(_, commit)| {
                let msg = commit.message_raw().ok()?.to_str().ok()?;

                Some(match options.parser.parse(msg) {
                    Ok(conventional_commit) => Ok(Commit {
                        conventional_commit,
                        commit,
                    }),
                    Err(e) => Err((e.into(), commit)),
                })
            }))
        };

        Ok(revwalk)
    }

    fn semver_tags(
        &'repo self,
        prefix: &str,
    ) -> Result<Vec<(semver::Version, Self::CommitTrait)>, ConvcoError> {
        let versions = self.version_tags(prefix, &VersionScheme::Semver)?;
        Ok(versions
            .into_iter()
            .filter_map(|(version, commit)| match version {
                VersionTag::Semver(version) => Some((version, commit)),
                VersionTag::Calver(_) => None,
            })
            .collect())
    }

    fn version_tags(
        &'repo self,
        prefix: &str,
        scheme: &VersionScheme,
    ) -> Result<Vec<(VersionTag, Self::CommitTrait)>, ConvcoError> {
        let mut versions = self
            .references()?
            .tags()?
            .flatten()
            .filter_map(|mut tag| {
                let name = tag.name().as_bstr().strip_prefix(b"refs/tags/").unwrap();
                if name.starts_with(prefix.as_bytes()) {
                    let name = name.strip_prefix(prefix.as_bytes()).unwrap();
                    let name = name.to_str().ok()?;
                    let version = match scheme {
                        VersionScheme::Semver => {
                            VersionTag::Semver(semver::Version::parse(name).ok()?)
                        }
                        VersionScheme::Calver(format) => {
                            VersionTag::Calver(format.parse_version(name)?)
                        }
                    };
                    let commit = tag
                        .peel_to_commit()
                        .ok()?
                        .detach()
                        .attach(self)
                        .into_commit();
                    Some((version, commit))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        versions.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(versions)
    }

    fn revparse_single(&'repo self, spec: &str) -> Result<Self::CommitTrait, ConvcoError> {
        Ok(self.rev_parse_single(spec)?.object()?.peel_to_commit()?)
    }

    fn revision_time(
        &'repo self,
        spec: &str,
        commit: &Self::CommitTrait,
    ) -> Result<jiff::ZonedDateTime, ConvcoError> {
        if let Some(time) = self
            .rev_parse_single(spec)
            .ok()
            .and_then(|revision| revision.object().ok())
            .and_then(|object| object.try_into_tag().ok())
            .and_then(|tag| {
                tag.tagger()
                    .ok()
                    .flatten()
                    .and_then(|tagger| tagger.time().ok())
            })
        {
            zoned_from_git_time(time.seconds, time.offset)
        } else {
            commit.commit_time()
        }
    }
}

/// Put the commits of a walk from `tip` in the order documented on [`Repo::revwalk`].
///
/// The commit time sorting of gix agrees with it except for commits of the same second, which it
/// returns in an arbitrary order.
fn newest_first<'repo>(
    tip: gix::ObjectId,
    walk: impl Iterator<Item = gix::revision::walk::Info<'repo>>,
) -> Vec<gix::revision::walk::Info<'repo>> {
    let mut commits: HashMap<_, _> = walk.map(|info| (info.id, info)).collect();
    let mut sorted = Vec::with_capacity(commits.len());
    let mut queued = HashSet::from([tip]);
    let mut queue = BinaryHeap::new();
    let mut discovered = 0usize;
    if let Some(info) = commits.get(&tip) {
        queue.push((info.commit_time(), Reverse(discovered), tip));
    }
    while let Some((_, _, id)) = queue.pop() {
        let Some(info) = commits.remove(&id) else {
            continue;
        };
        for parent in &info.parent_ids {
            // Parents that are not part of the walk are hidden.
            if let Some(parent_info) = commits.get(parent) {
                if queued.insert(*parent) {
                    discovered += 1;
                    queue.push((parent_info.commit_time(), Reverse(discovered), *parent));
                }
            }
        }
        sorted.push(info);
    }
    sorted
}

fn zoned_from_git_time(
    seconds: i64,
    offset_seconds: i32,
) -> Result<jiff::ZonedDateTime, ConvcoError> {
    let timestamp = Timestamp::from_second(seconds)?;
    let tz = TimeZone::fixed(Offset::from_seconds(offset_seconds)?);

    Ok(timestamp.to_zoned_datetime(tz))
}

trait GixExt {
    fn commit_changes_path(
        &self,
        commit: &gix::Commit,
        parent_ids: &ParentIds,
        pathspec: &mut Pathspec,
    ) -> bool;
}

impl GixExt for gix::Repository {
    fn commit_changes_path(
        &self,
        commit: &gix::Commit,
        parent_ids: &ParentIds,
        pathspec: &mut Pathspec,
    ) -> bool {
        let Ok(new_tree) = commit.tree() else {
            return false;
        };

        let mut contains_changes = false;
        if parent_ids.is_empty() {
            let empty_tree = self.empty_tree();
            let Ok(mut changes) = empty_tree.changes() else {
                return false;
            };
            let _ = changes.for_each_to_obtain_tree(&new_tree, |change| {
                let is_file_change = change.entry_mode().is_blob();
                if is_file_change && pathspec.is_included(change.location(), None) {
                    contains_changes = true;
                    Ok::<Action, Infallible>(Action::Continue(()))
                } else {
                    Ok(Action::Continue(()))
                }
            });
            contains_changes
        } else {
            let Some(parent_id) = commit.parent_ids().next() else {
                return false;
            };
            let Ok(parent_commit) = self.find_commit(parent_id) else {
                return false;
            };
            let Ok(other_tree) = parent_commit.tree() else {
                return false;
            };
            let Ok(mut changes) = other_tree.changes() else {
                return false;
            };
            let _ = changes.for_each_to_obtain_tree(&new_tree, |change| {
                let is_file_change = change.entry_mode().is_blob();
                if is_file_change && pathspec.is_included(change.location(), None) {
                    contains_changes = true;
                    Ok::<Action, Infallible>(Action::Break(()))
                } else {
                    Ok(Action::Continue(()))
                }
            });
            contains_changes
        }
    }
}
