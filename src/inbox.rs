//! Every conversation on a review — GitHub threads, local notes, and unsent drafts — as one ordered queue.

use crate::{
    diff::DiffLine,
    model::{ChangedFile, DraftComment, ReviewComment},
    thread::{matches_anchor, threads},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Unresolved, and the last word is someone else's.
    NeedsYou,
    /// Unresolved, and the last word is yours.
    Waiting,
    Draft,
    Resolved,
    /// Its line is no longer in the displayed diff, so it cannot be visited.
    Outdated,
}

impl Status {
    pub fn is_open(self) -> bool {
        matches!(self, Self::NeedsYou | Self::Waiting | Self::Draft)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs you",
            Self::Waiting => "waiting",
            Self::Draft => "draft",
            Self::Resolved => "resolved",
            Self::Outdated => "outdated",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A thread, by the id of its first comment.
    Thread(u64),
    /// An unsent draft, by its index in the review's drafts.
    Draft(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub target: Target,
    pub file: Option<usize>,
    /// Row in the file's displayed diff lines.
    pub position: Option<usize>,
    pub path: String,
    pub line_label: String,
    pub author: String,
    pub body: String,
    pub replies: usize,
    pub status: Status,
}

impl Item {
    /// Where `}` and `{` can stop: an open item on a displayed line.
    pub fn stop(&self) -> Option<(usize, usize)> {
        self.status.is_open().then_some(())?;
        Some((self.file?, self.position?))
    }
}

/// Lists threads and drafts in sidebar file order, then diff order; items without a displayed line come last.
pub fn items(
    files: &[ChangedFile],
    lines: &[Vec<DiffLine>],
    comments: &[ReviewComment],
    drafts: &[DraftComment],
    resolved: impl Fn(u64) -> bool,
    mine: impl Fn(&str) -> bool,
) -> Vec<Item> {
    let locate = |path: &str, anchor: Option<(crate::model::Side, u32)>| {
        let file = files.iter().position(|file| {
            file.filename == path || file.previous_filename.as_deref() == Some(path)
        });
        let position = file.zip(anchor).and_then(|(file, (side, line))| {
            lines
                .get(file)?
                .iter()
                .position(|row| matches_anchor(row, &side, line))
        });
        (file, position)
    };
    let mut items = Vec::new();
    for thread in threads(comments) {
        let (file, position) = locate(&thread.root.path, thread.anchor());
        let last = thread.replies.last().copied().unwrap_or(thread.root);
        let status = if resolved(thread.root.id) {
            Status::Resolved
        } else if position.is_none() {
            Status::Outdated
        } else if mine(&last.author) {
            Status::Waiting
        } else {
            Status::NeedsYou
        };
        items.push(Item {
            target: Target::Thread(thread.root.id),
            file,
            position,
            path: thread.root.path.clone(),
            line_label: thread.line_label(),
            author: thread.root.author.clone(),
            body: thread.root.body.clone(),
            replies: thread.replies.len(),
            status,
        });
    }
    for (index, draft) in drafts.iter().enumerate() {
        let (file, position) = locate(&draft.path, Some((draft.side.clone(), draft.line)));
        items.push(Item {
            target: Target::Draft(index),
            file,
            position,
            path: draft.path.clone(),
            line_label: draft.line_label(),
            author: "you".into(),
            body: draft.body.clone(),
            replies: 0,
            status: if position.is_some() {
                Status::Draft
            } else {
                Status::Outdated
            },
        });
    }
    items.sort_by_key(|item| {
        (
            item.file.is_none(),
            item.file,
            item.position.is_none(),
            item.position,
        )
    });
    items
}

/// The next (or previous) stop after `from`, wrapping around; `from` is a file and a row in it.
pub fn step(items: &[Item], from: (usize, usize), forward: bool) -> Option<usize> {
    let mut stops = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| Some((item.stop()?, index)))
        .collect::<Vec<_>>();
    stops.sort_unstable();
    let found = if forward {
        stops
            .iter()
            .find(|(stop, _)| *stop > from)
            .or(stops.first())
    } else {
        stops
            .iter()
            .rev()
            .find(|(stop, _)| *stop < from)
            .or(stops.last())
    };
    found.map(|(_, index)| *index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{diff::parse_patch, model::Side};

    fn file(name: &str) -> ChangedFile {
        ChangedFile {
            filename: name.into(),
            previous_filename: None,
            status: "modified".into(),
            additions: 2,
            deletions: 1,
            patch: None,
        }
    }

    fn comment(
        id: u64,
        parent: Option<u64>,
        path: &str,
        line: Option<u32>,
        author: &str,
    ) -> ReviewComment {
        ReviewComment {
            id,
            path: path.into(),
            body: format!("Comment {id}"),
            author: author.into(),
            line,
            original_line: line,
            side: "RIGHT".into(),
            start_line: None,
            start_side: None,
            in_reply_to_id: parent,
        }
    }

    fn draft(path: &str, line: u32) -> DraftComment {
        DraftComment {
            path: path.into(),
            line,
            side: Side::Right,
            start_line: None,
            start_side: None,
            body: "Draft".into(),
        }
    }

    fn fixture() -> (Vec<ChangedFile>, Vec<Vec<DiffLine>>) {
        let patch = "@@ -1,3 +1,4 @@\n one\n-two\n+TWO\n+three\n four";
        (
            vec![file("a.rs"), file("b.rs")],
            vec![parse_patch(patch), parse_patch(patch)],
        )
    }

    #[test]
    fn the_last_word_decides_whose_turn_it_is_and_resolution_wins() {
        let (files, lines) = fixture();
        let comments = [
            comment(1, None, "a.rs", Some(2), "alex"),
            comment(2, None, "a.rs", Some(3), "alex"),
            comment(3, Some(2), "a.rs", Some(3), "me"),
            comment(4, None, "b.rs", Some(1), "alex"),
            comment(5, None, "a.rs", None, "alex"),
        ];
        let items = items(
            &files,
            &lines,
            &comments,
            &[],
            |id| id == 4,
            |author| author == "me",
        );
        let status = |id| {
            items
                .iter()
                .find(|item| item.target == Target::Thread(id))
                .unwrap()
                .status
        };
        assert_eq!(status(1), Status::NeedsYou);
        assert_eq!(status(2), Status::Waiting);
        assert_eq!(status(4), Status::Resolved);
        assert_eq!(status(5), Status::Outdated);
        let replied = items
            .iter()
            .find(|item| item.target == Target::Thread(2))
            .unwrap();
        assert_eq!(replied.replies, 1);
    }

    #[test]
    fn items_follow_file_then_diff_order_with_drafts_interleaved_and_outdated_last() {
        let (files, lines) = fixture();
        let comments = [
            comment(9, None, "b.rs", Some(1), "alex"),
            comment(8, None, "a.rs", Some(4), "alex"),
            comment(7, None, "gone.rs", Some(1), "alex"),
        ];
        let drafts = [draft("a.rs", 2), draft("b.rs", 4)];
        let order = items(&files, &lines, &comments, &drafts, |_| false, |_| false)
            .into_iter()
            .map(|item| item.target)
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            [
                Target::Draft(0),
                Target::Thread(8),
                Target::Thread(9),
                Target::Draft(1),
                Target::Thread(7),
            ]
        );
    }

    #[test]
    fn stepping_visits_only_open_items_on_displayed_lines_and_wraps_both_ways() {
        let (files, lines) = fixture();
        let comments = [
            comment(1, None, "a.rs", Some(2), "alex"),
            comment(2, None, "a.rs", Some(3), "alex"),
            comment(3, None, "b.rs", Some(1), "alex"),
            comment(4, None, "b.rs", None, "alex"),
        ];
        let items = items(&files, &lines, &comments, &[], |id| id == 2, |_| false);
        let target = |index: Option<usize>| index.map(|index| items[index].target.clone());
        let a2 = items[0].stop().unwrap();
        assert_eq!(target(step(&items, (0, 0), true)), Some(Target::Thread(1)));
        assert_eq!(target(step(&items, a2, true)), Some(Target::Thread(3)));
        let b1 = items
            .iter()
            .find_map(|item| (item.target == Target::Thread(3)).then(|| item.stop().unwrap()))
            .unwrap();
        assert_eq!(target(step(&items, b1, true)), Some(Target::Thread(1)));
        assert_eq!(target(step(&items, a2, false)), Some(Target::Thread(3)));
        assert_eq!(target(step(&items, b1, false)), Some(Target::Thread(1)));
        assert_eq!(step(&items[1..2], (0, 0), true), None);
    }

    #[test]
    fn a_draft_whose_line_left_the_diff_is_outdated_not_open() {
        let (files, lines) = fixture();
        let items = items(
            &files,
            &lines,
            &[],
            &[draft("a.rs", 99)],
            |_| false,
            |_| false,
        );
        assert_eq!(items[0].status, Status::Outdated);
        assert!(items[0].stop().is_none());
    }
}
