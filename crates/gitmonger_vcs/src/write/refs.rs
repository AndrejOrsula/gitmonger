//! Ref names and targets, prefix listings and reachability.

use gix::date::SecondsSinceUnixEpoch;
use gix::objs::Kind;
use gix::refs::{FullName, TargetRef};
use gix::shallow::Commits;
use gix::{Commit, ObjectId};
use std::collections::{BinaryHeap, HashMap, TryReserveError};
use std::fmt::Display;

use crate::limits::MAX_COMMIT_BYTES;

use super::{BackendError, RefValue, Writer};

impl Writer {
    pub(super) fn ref_name(name: &str) -> Result<FullName, BackendError> {
        name.to_owned()
            .try_into()
            .map_err(|source| BackendError::RefEdit {
                name: name.to_owned(),
                message: format!("invalid reference name `{name}`: {source}"),
            })
    }

    pub(super) fn ref_target(&self, name: &str) -> Result<Option<String>, BackendError> {
        let Some(mut reference) =
            self.repo
                .try_find_reference(name)
                .map_err(|source| BackendError::Repository {
                    code: "repo.refs".to_owned(),
                    message: format!("could not read reference `{name}`: {source}"),
                })?
        else {
            return Ok(None);
        };
        reference
            .peel_to_id()
            .map(|id| Some(id.to_string()))
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not peel reference `{name}`: {source}"),
            })
    }

    /// List direct references under `prefix`, failing once more than `limit`
    /// references, direct or symbolic, have been read.
    pub(super) fn refs_with_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<RefValue>, BackendError> {
        let references = self
            .repo
            .references()
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not initialize reference iteration: {source}"),
            })?;
        let iter = references
            .prefixed(prefix)
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not select reference prefix `{prefix}`: {source}"),
            })?;
        let mut values = Vec::new();
        let mut seen = 0usize;
        for reference in iter {
            let reference = reference.map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not read a reference under `{prefix}`: {source}"),
            })?;
            seen = seen.saturating_add(1);
            if seen > limit {
                return Err(super::support::ref_limit_error(prefix, limit));
            }
            let TargetRef::Object(oid) = reference.target() else {
                continue;
            };
            values.try_reserve(1).map_err(|error| {
                BackendError::new(
                    "repo.resources",
                    format!("could not allocate references under `{prefix}`: {error}"),
                )
            })?;
            values.push(RefValue {
                name: reference.name().to_string(),
                oid: oid.to_string(),
            });
        }
        values.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        Ok(values)
    }

    /// Return the names of `remotes`, in order, whose history contains
    /// `target`.
    ///
    /// No ancestor of the target can contain it, so proving a reference does
    /// not contain the target need not exhaust its history. As in Git's
    /// merge-base search, one walk marks, newest committer time first, the
    /// commits reachable from the remote tips and the target's ancestors, and
    /// stops once every commit reachable from a tip has been expanded or is
    /// known to be an ancestor of the target. Commit times decide only the
    /// order, so clock skew can lengthen the walk but not change its answer,
    /// and the walk usually ends near the target's merge bases instead of
    /// at the root commits. Once a tip reaches the target, a memoized
    /// depth-first search over the commits the tips reached attributes it to
    /// each reference.
    ///
    /// `limit` bounds the distinct commits the walk records and, separately,
    /// the commits and parents the attribution holds; reaching either bound
    /// refuses with `repo.resources` instead of reporting unexplored history
    /// as unpublished. Like Git, the walk treats the commits listed in a
    /// shallow repository's `shallow` file as having no parents.
    pub(super) fn remote_refs_containing(
        &self,
        target: ObjectId,
        remotes: Vec<RefValue>,
        limit: usize,
    ) -> Result<Vec<String>, BackendError> {
        let shallow = self
            .repo
            .shallow_commits()
            .map_err(|source| BackendError::Repository {
                code: "repo.rev_walk".to_owned(),
                message: format!("could not read the shallow commit list: {source}"),
            })?;
        let mut walk = Publication {
            target,
            limit,
            shallow,
            marks: HashMap::new(),
            queue: BinaryHeap::new(),
            live: 0,
            reached: false,
        };
        if !walk.is_shallow(target) {
            let commit = self.publication_commit(target)?;
            let decoded = commit
                .decode()
                .map_err(|source| walk_error(target, &source))?;
            for parent in decoded.parents() {
                self.publication_mark(&mut walk, parent, ANCESTOR)?;
            }
        }
        let mut tips = Vec::new();
        tips.try_reserve(remotes.len())
            .map_err(|error| allocation_error(&error))?;
        for remote in &remotes {
            let tip = Self::object_id(&remote.oid)?;
            tips.push(tip);
            self.publication_mark(&mut walk, tip, REMOTE)?;
        }
        self.publication_walk(&mut walk)?;
        if !walk.reached {
            return Ok(Vec::new());
        }

        let mut search = Vec::new();
        let mut entered = 0;
        let mut containing = Vec::new();
        for (remote, tip) in remotes.into_iter().zip(tips) {
            if self.publication_contains(&mut walk, &mut search, &mut entered, tip)? {
                containing
                    .try_reserve(1)
                    .map_err(|error| allocation_error(&error))?;
                containing.push(remote.name);
            }
        }
        Ok(containing)
    }

    /// Expand marked commits, newest first, until none reachable from a
    /// remote tip is left to expand outside the target's ancestry.
    ///
    /// A commit passes each flag to its parents once: a target ancestor
    /// passes only [`ANCESTOR`], since nothing below it can contain the
    /// target, and any other commit passes [`REMOTE`]. A commit that gains a
    /// flag after it was expanded is queued again.
    fn publication_walk(&self, walk: &mut Publication) -> Result<(), BackendError> {
        while walk.live > 0 {
            let Some((_, id)) = walk.queue.pop() else {
                return Err(walk_error(
                    walk.target,
                    &"the publication walk lost its queue",
                ));
            };
            let Some(mark) = walk.marks.get_mut(&id) else {
                return Err(walk_error(id, &"the publication walk lost a queued commit"));
            };
            if mark.is_live() {
                walk.live = walk.live.saturating_sub(1);
            }
            let fresh = mark.flags & !mark.passed;
            mark.queued = false;
            mark.passed = mark.flags;
            let flag = if mark.flags & ANCESTOR == 0 {
                fresh & REMOTE
            } else {
                fresh & ANCESTOR
            };
            if flag == 0 || walk.is_shallow(id) {
                continue;
            }
            let commit = self.publication_commit(id)?;
            let decoded = commit.decode().map_err(|source| walk_error(id, &source))?;
            for parent in decoded.parents() {
                self.publication_mark(walk, parent, flag)?;
            }
        }
        Ok(())
    }

    /// Add `flag` to commit `id`, recording the commit first if it is new
    /// and queueing it if the flag is new to it. The target itself is never
    /// recorded: [`REMOTE`] reaching it is the walk's finding.
    fn publication_mark(
        &self,
        walk: &mut Publication,
        id: ObjectId,
        flag: u8,
    ) -> Result<(), BackendError> {
        if id == walk.target {
            walk.reached |= flag == REMOTE;
            return Ok(());
        }
        if !walk.marks.contains_key(&id) {
            if walk.marks.len() >= walk.limit {
                return Err(walk.exceeded());
            }
            let commit = self.publication_commit(id)?;
            let time = commit
                .decode()
                .and_then(|decoded| decoded.time())
                .map_err(|source| walk_error(id, &source))?
                .seconds;
            walk.marks
                .try_reserve(1)
                .map_err(|error| allocation_error(&error))?;
            walk.marks.insert(
                id,
                Mark {
                    time,
                    flags: 0,
                    passed: 0,
                    queued: false,
                    contains: None,
                },
            );
        }
        let Some(mark) = walk.marks.get_mut(&id) else {
            return Err(walk_error(
                id,
                &"the publication walk lost a recorded commit",
            ));
        };
        if mark.flags & flag == flag {
            return Ok(());
        }
        let was_live = mark.is_live();
        mark.flags |= flag;
        if !mark.queued {
            walk.queue
                .try_reserve(1)
                .map_err(|error| allocation_error(&error))?;
            walk.queue.push((mark.time, id));
            mark.queued = true;
        }
        match (was_live, mark.is_live()) {
            (false, true) => walk.live = walk.live.saturating_add(1),
            (true, false) => walk.live = walk.live.saturating_sub(1),
            _ => {}
        }
        Ok(())
    }

    /// Decide whether the history of `tip`, a commit the walk marked, contains
    /// the target.
    ///
    /// The stack holds [`Visit::Exit`] for each commit on the current path,
    /// each a parent of the one below it, and [`Visit::Enter`] for parents
    /// not yet decided. Every parent of a commit the tips reached outside the
    /// target's ancestry was marked during the walk, and a target ancestor
    /// cannot contain the target, so the search reads no commit the walk did
    /// not mark. When the target is reached, every commit on the path
    /// contains it; a commit whose parents are all decided without it does
    /// not. Answers persist across tips in [`Mark::contains`].
    fn publication_contains(
        &self,
        walk: &mut Publication,
        stack: &mut Vec<Visit>,
        entered: &mut usize,
        tip: ObjectId,
    ) -> Result<bool, BackendError> {
        stack.clear();
        push_visit(walk, stack, Visit::Enter(tip))?;
        while let Some(visit) = stack.pop() {
            let id = match visit {
                Visit::Exit(id) => {
                    walk.decide(id, false)?;
                    continue;
                }
                Visit::Enter(id) => id,
            };
            let contains = if id == walk.target {
                Some(true)
            } else {
                let Some(mark) = walk.marks.get(&id) else {
                    return Err(walk_error(
                        id,
                        &"the publication walk did not mark a commit the remote tips reach",
                    ));
                };
                match mark.contains {
                    Some(contains) => Some(contains),
                    None if mark.flags & ANCESTOR != 0 || walk.is_shallow(id) => {
                        walk.decide(id, false)?;
                        Some(false)
                    }
                    None => None,
                }
            };
            match contains {
                Some(true) => {
                    for visit in stack.drain(..) {
                        if let Visit::Exit(id) = visit {
                            walk.decide(id, true)?;
                        }
                    }
                    return Ok(true);
                }
                Some(false) => continue,
                None => {}
            }
            *entered = entered
                .checked_add(1)
                .filter(|entered| *entered <= walk.limit)
                .ok_or_else(|| walk.exceeded())?;
            push_visit(walk, stack, Visit::Exit(id))?;
            let first_parent = stack.len();
            let commit = self.publication_commit(id)?;
            let decoded = commit.decode().map_err(|source| walk_error(id, &source))?;
            for parent in decoded.parents() {
                push_visit(walk, stack, Visit::Enter(parent))?;
            }
            // Parents pop in recorded order, first parent first.
            if let Some(parents) = stack.get_mut(first_parent..) {
                parents.reverse();
            }
        }
        Ok(false)
    }

    /// Read commit `id` after its header shows a commit within
    /// [`MAX_COMMIT_BYTES`].
    fn publication_commit(&self, id: ObjectId) -> Result<Commit<'_>, BackendError> {
        let header = self
            .repo
            .find_header(id)
            .map_err(|source| walk_error(id, &source))?;
        if header.kind() != Kind::Commit {
            return Err(walk_error(
                id,
                &format!("object is {}, expected commit", header.kind()),
            ));
        }
        if header.size() > MAX_COMMIT_BYTES {
            return Err(super::support::resource_error(format!(
                "commit `{id}` has {} bytes; limit is {MAX_COMMIT_BYTES} bytes",
                header.size()
            )));
        }
        self.repo
            .find_commit(id)
            .map_err(|source| walk_error(id, &source))
    }
}

/// Reachable from a remote tip.
const REMOTE: u8 = 1;
/// An ancestor of the target, which therefore cannot contain it.
const ANCESTOR: u8 = 2;

/// What the publication walk knows about one commit.
struct Mark {
    /// Committer time in seconds; the walk expands the newest commit first.
    time: SecondsSinceUnixEpoch,
    /// [`REMOTE`] and [`ANCESTOR`] as reached so far.
    flags: u8,
    /// The flags already passed to the parents.
    passed: u8,
    /// Whether the commit waits in the queue.
    queued: bool,
    /// Whether its history contains the target, once attributed.
    contains: Option<bool>,
}

impl Mark {
    /// Queued with a [`REMOTE`] flag still to pass and not a target
    /// ancestor: the walk cannot end while such a commit exists.
    fn is_live(&self) -> bool {
        self.queued && self.flags & ANCESTOR == 0 && self.flags & !self.passed & REMOTE != 0
    }
}

/// State of one publication check.
struct Publication {
    /// The commit whose publication is checked.
    target: ObjectId,
    /// Bound on marked commits, and on attribution steps and pending parents.
    limit: usize,
    /// Commits of a shallow repository whose parents are not present, sorted.
    shallow: Option<Commits>,
    /// Every commit the walk reached, except the target.
    marks: HashMap<ObjectId, Mark>,
    /// Marked commits with a flag to pass, by committer time; each at most
    /// once.
    queue: BinaryHeap<(SecondsSinceUnixEpoch, ObjectId)>,
    /// Queued commits for which [`Mark::is_live`] holds.
    live: usize,
    /// Whether [`REMOTE`] reached the target.
    reached: bool,
}

impl Publication {
    fn is_shallow(&self, id: ObjectId) -> bool {
        self.shallow
            .as_ref()
            .is_some_and(|shallow| shallow.binary_search(&id).is_ok())
    }

    fn decide(&mut self, id: ObjectId, contains: bool) -> Result<(), BackendError> {
        let Some(mark) = self.marks.get_mut(&id) else {
            return Err(walk_error(
                id,
                &"the publication walk lost a recorded commit",
            ));
        };
        mark.contains = Some(contains);
        Ok(())
    }

    fn exceeded(&self) -> BackendError {
        super::support::resource_error(format!(
            "the publication check exceeds {} commits of history under `refs/remotes/`; it \
             cannot prove the target unpublished",
            self.limit
        ))
    }
}

/// One step of the attribution search's explicit depth-first stack.
enum Visit {
    /// Decide whether a commit's history contains the target.
    Enter(ObjectId),
    /// Every parent of an entered commit was decided without the target.
    Exit(ObjectId),
}

/// Push `visit`, unless the stack already holds `limit` steps.
fn push_visit(
    walk: &Publication,
    stack: &mut Vec<Visit>,
    visit: Visit,
) -> Result<(), BackendError> {
    if stack.len() >= walk.limit {
        return Err(walk.exceeded());
    }
    stack
        .try_reserve(1)
        .map_err(|error| allocation_error(&error))?;
    stack.push(visit);
    Ok(())
}

fn walk_error(id: ObjectId, source: &dyn Display) -> BackendError {
    BackendError::Repository {
        code: "repo.rev_walk".to_owned(),
        message: format!("could not walk remote history at `{id}`: {source}"),
    }
}

fn allocation_error(error: &TryReserveError) -> BackendError {
    super::support::resource_error(format!("could not allocate the publication check: {error}"))
}
