//! The strip of open connections above the workspace: what each chip shows
//! and which connection is active after one closes. No GPUI here.

use yadbc_core::connections::Connection;

/// Returning to the original database clears the override for pinned agents.
pub fn database_override<'a>(initial: Option<&str>, selected: &'a str) -> Option<&'a str> {
    (initial != Some(selected)).then_some(selected)
}

/// What to do with a newly connected session.
#[derive(Debug, PartialEq)]
pub enum Destination {
    New,
    Activate(usize),
    Replace(usize),
}

/// A saved id survives edits to the server, database and read-only setting.
/// Filing it under another group, or changing what agents may do, changes
/// nothing about the session; a new name or colour needs a new chip.
pub fn destination<'a>(open: impl Iterator<Item = Option<&'a Connection>>, saved: Option<&Connection>) -> Destination {
    let Some(saved) = saved else { return Destination::New };
    for (i, current) in open.enumerate() {
        if let Some(current) = current && current.id == saved.id {
            let same = current.same_target(saved) && current.name == saved.name && current.color == saved.color;
            return if same { Destination::Activate(i) } else { Destination::Replace(i) };
        }
    }
    Destination::New
}

/// Whether a workspace opened from `current` is still on a saved connection.
/// Once that's edited to point elsewhere, the workspace isn't it any more,
/// though they share an id: agents mustn't reach one through the other.
pub fn still_saved<'a>(current: &Connection, mut saved: impl Iterator<Item = &'a Connection>) -> bool {
    saved.any(|c| c.id == current.id && current.same_target(c))
}

/// How a connection's chip is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chip {
    /// Colour, name and engine.
    Labeled,
    /// Initials in a ring of the connection's colour; the name is in the tooltip.
    Initials,
    /// No room even for initials: listed in the "more" menu instead.
    More,
}

/// Room each kind of chip takes, in pixels.
#[derive(Clone, Copy, Debug)]
pub struct Sizes {
    pub initials: f32,
    /// The "N more" button, when there is one.
    pub more: f32,
    /// Between chips.
    pub gap: f32,
}

/// Decides how each chip is drawn, given each one's labeled width and the
/// room there is. All labeled when they fit; else only the active one keeps
/// its name and the rest shrink to initials; else the ones that still don't
/// fit go to the "more" menu, in order. The active chip is always drawn
/// labeled, even when it alone is wider than the room.
pub fn fit(labeled: &[f32], active: Option<usize>, sizes: Sizes, room: f32) -> Vec<Chip> {
    let gaps = |n: usize| sizes.gap * n.saturating_sub(1) as f32;
    if labeled.iter().sum::<f32>() + gaps(labeled.len()) <= room {
        return vec![Chip::Labeled; labeled.len()];
    }
    let is_active = |i: usize| active == Some(i);
    let shrunk: f32 = labeled.iter().enumerate().map(|(i, w)| if is_active(i) { *w } else { sizes.initials }).sum();
    if shrunk + gaps(labeled.len()) <= room {
        return (0..labeled.len()).map(|i| if is_active(i) { Chip::Labeled } else { Chip::Initials }).collect();
    }
    // The active chip and the "more" button are always shown.
    let mut used = active.map_or(0.0, |a| labeled[a] + sizes.gap) + sizes.more;
    (0..labeled.len())
        .map(|i| {
            if is_active(i) {
                return Chip::Labeled;
            }
            if used + sizes.initials + sizes.gap <= room {
                used += sizes.initials + sizes.gap;
                Chip::Initials
            } else {
                Chip::More
            }
        })
        .collect()
}

/// Up to two letters for a collapsed chip: the first of each word
/// ("billing-prod" → "BP"), or the first two of a single word ("scratch" → "Sc").
pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    match words.as_slice() {
        [] => "?".into(),
        [one] => {
            let mut chars = one.chars();
            chars.next().into_iter().flat_map(char::to_uppercase).chain(chars.next()).collect()
        }
        many => many.iter().take(2).filter_map(|w| w.chars().next()).flat_map(char::to_uppercase).collect(),
    }
}

/// The active index once the chip at `closed` is gone, with `left` chips
/// remaining: the one after it, else the one before. `None` when none are left.
pub fn after_close(active: usize, closed: usize, left: usize) -> Option<usize> {
    if left == 0 {
        return None;
    }
    Some(if closed < active { active - 1 } else { active.min(left - 1) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Chip::*;

    const SIZES: Sizes = Sizes { initials: 32.0, more: 80.0, gap: 4.0 };

    #[test]
    fn switching_back_restores_the_original_target() {
        assert_eq!(database_override(Some("shop"), "archive"), Some("archive"));
        assert_eq!(database_override(Some("shop"), "shop"), None);
    }

    #[test]
    fn only_unchanged_connections_reuse_the_workspace() {
        use yadbc_core::connections::Kind;
        let mut saved = Connection::new("local".into(), Kind::Sqlite { path: "a.db".into() });
        let old = saved.clone();
        let open = || [None, Some(&old)].into_iter();
        assert_eq!(destination(open(), None), Destination::New);
        assert_eq!(destination(open(), Some(&saved)), Destination::Activate(1));
        saved.group = Some("shop".into());
        assert_eq!(destination(open(), Some(&saved)), Destination::Activate(1), "moved to a group");
        saved.agents = Some(yadbc_core::access::Access::Disabled);
        assert_eq!(destination(open(), Some(&saved)), Destination::Activate(1), "closed to agents");
        saved.read_only = true;
        assert_eq!(destination(open(), Some(&saved)), Destination::Replace(1));
        saved.read_only = false;
        saved.confirm = yadbc_core::connections::Confirm::Writes;
        assert_eq!(destination(open(), Some(&saved)), Destination::Replace(1), "asks about more than the open one");
        saved.confirm = old.confirm;
        saved.timeout = std::num::NonZeroU32::new(5);
        assert_eq!(destination(open(), Some(&saved)), Destination::Replace(1), "has another timeout");
        saved.timeout = None;
        saved.name = "renamed".into();
        assert_eq!(destination(open(), Some(&saved)), Destination::Replace(1), "its chip shows the name");
        saved.name = "local".into();
        saved.kind = Kind::Sqlite { path: "b.db".into() };
        assert_eq!(destination(open(), Some(&saved)), Destination::Replace(1));
    }

    #[test]
    fn a_workspace_stops_being_a_connection_that_points_elsewhere() {
        use yadbc_core::connections::Kind;
        let old = Connection::new("prod".into(), Kind::Sqlite { path: "prod.db".into() });
        let mut saved = Connection { name: "shop".into(), color: Some("red".into()), group: Some("g".into()), ..old.clone() };
        saved.agents = Some(yadbc_core::access::Access::ReadWrite);
        assert!(still_saved(&old, [&saved].into_iter()));
        saved.kind = Kind::Sqlite { path: "dev.db".into() };
        assert!(!still_saved(&old, [&saved].into_iter()));
        assert!(!still_saved(&old, [].into_iter()));
    }

    #[test]
    fn all_labeled_when_they_fit() {
        assert_eq!(fit(&[100.0, 100.0], Some(0), SIZES, 204.0), vec![Labeled, Labeled]);
    }

    #[test]
    fn shrinks_all_but_the_active_one_first() {
        // 100 + 32 + 32 + two gaps = 172.
        assert_eq!(fit(&[100.0, 100.0, 100.0], Some(1), SIZES, 172.0), vec![Initials, Labeled, Initials]);
    }

    #[test]
    fn the_rest_go_to_the_more_menu_in_order() {
        // Shrunk, six need 280. Active 100 + gap and "more" 80 leave room for
        // one initials chip (32 + gap) in 220.
        let chips = fit(&[100.0; 6], Some(2), SIZES, 220.0);
        assert_eq!(chips, vec![Initials, More, Labeled, More, More, More]);
    }

    #[test]
    fn the_active_chip_shows_even_without_room() {
        assert_eq!(fit(&[500.0, 100.0], Some(0), SIZES, 120.0), vec![Labeled, More]);
    }

    #[test]
    fn no_active_chip_while_picking_another() {
        assert_eq!(fit(&[100.0, 100.0], None, SIZES, 100.0), vec![Initials, Initials]);
        // Four initials need 140; "more" (80) leaves room for one (36) in 118.
        assert_eq!(fit(&[100.0; 4], None, SIZES, 118.0), vec![Initials, More, More, More]);
    }

    #[test]
    fn initials_from_words_or_one_word() {
        assert_eq!(initials("billing-prod"), "BP");
        assert_eq!(initials("orders prod eu"), "OP");
        assert_eq!(initials("scratch"), "Sc");
        assert_eq!(initials("x"), "X");
        assert_eq!(initials("--"), "?");
        assert_eq!(initials("ñandú_db"), "ÑD");
    }

    #[test]
    fn closing_keeps_the_active_one_or_takes_its_neighbour() {
        assert_eq!(after_close(2, 0, 3), Some(1), "one before it closed");
        assert_eq!(after_close(1, 3, 3), Some(1), "one after it closed");
        assert_eq!(after_close(1, 1, 2), Some(1), "it closed: the next");
        assert_eq!(after_close(2, 2, 2), Some(1), "the last closed: the one before");
        assert_eq!(after_close(0, 0, 0), None);
    }
}
