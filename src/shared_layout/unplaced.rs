//! Live terminals of the local core that no block of the shared layout shows: started with
//! `hc run`, by an agent through hc, parked by herdr-app, or left unclaimed by an earlier herdr.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::api::schema::UnplacedTerminalInfo;

/// How long a terminal that something else is about to place must stay unplaced to be listed.
/// herdr-app adopts a terminal with a `herdr.space` label within about a second of seeing it,
/// and this server places its own terminals right after starting them.
pub(crate) const PLACEMENT_GRACE: Duration = Duration::from_secs(3);

const SESSION_LABEL: &str = "herdr.session";
const SPACE_LABEL: &str = "herdr.space";

/// What decides whether a listed terminal is unplaced, besides the core's own record.
pub(crate) struct Placement<'a> {
    /// Addresses in the shared layout document.
    pub placed: &'a HashSet<String>,
    /// Addresses this server is attached to (panes, popups).
    pub attached: &'a HashSet<String>,
    /// This server's `herdr.session` label.
    pub session: &'a str,
}

/// The unplaced terminals, from the last core listing and the layout applied since.
#[derive(Debug, Default)]
pub(crate) struct UnplacedSet {
    records: Vec<Value>,
    /// When each terminal in its grace period was first seen unplaced.
    first_seen: HashMap<String, Instant>,
    visible: Vec<UnplacedTerminalInfo>,
    /// Rises whenever `visible` changes.
    revision: u64,
}

impl UnplacedSet {
    /// Takes a fresh listing of live terminals; returns whether the visible list changed.
    pub(crate) fn update(
        &mut self,
        records: Vec<Value>,
        placement: &Placement<'_>,
        now: Instant,
    ) -> bool {
        self.records = records;
        self.refresh(placement, now)
    }

    /// Recomputes the visible list, as after the layout changed or time passed.
    pub(crate) fn refresh(&mut self, placement: &Placement<'_>, now: Instant) -> bool {
        let mut waiting = HashMap::new();
        let mut visible = Vec::new();
        for record in &self.records {
            let Some(address) = record.get("address").and_then(Value::as_str) else {
                continue;
            };
            if !is_candidate(record, address, placement) {
                continue;
            }
            if needs_grace(record, placement.session) {
                let since = self.first_seen.get(address).copied().unwrap_or(now);
                waiting.insert(address.to_owned(), since);
                if now.saturating_duration_since(since) < PLACEMENT_GRACE {
                    continue;
                }
            }
            visible.push(info(record, address));
        }
        self.first_seen = waiting;
        visible.sort_by(|left, right| {
            (left.created_ms, &left.address).cmp(&(right.created_ms, &right.address))
        });
        if visible == self.visible {
            return false;
        }
        self.visible = visible;
        self.revision += 1;
        true
    }

    pub(crate) fn visible(&self) -> &[UnplacedTerminalInfo] {
        &self.visible
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn get(&self, address: &str) -> Option<&UnplacedTerminalInfo> {
        self.visible
            .iter()
            .find(|terminal| terminal.address == address)
    }

    /// Forgets everything, as when sharing is off.
    pub(crate) fn clear(&mut self) -> bool {
        self.records.clear();
        self.first_seen.clear();
        if self.visible.is_empty() {
            return false;
        }
        self.visible.clear();
        self.revision += 1;
        true
    }

    /// Whether a terminal still in its grace period may become visible later.
    #[cfg(test)]
    pub(crate) fn has_waiting(&self) -> bool {
        !self.first_seen.is_empty()
    }
}

fn label<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get("labels")?.get(key)?.as_str()
}

fn is_candidate(record: &Value, address: &str, placement: &Placement<'_>) -> bool {
    // Other machines' terminals belong to the herdr server running there.
    if address.contains('/') {
        return false;
    }
    if record.get("state").and_then(Value::as_str) == Some("finished") {
        return false;
    }
    if placement.placed.contains(address) || placement.attached.contains(address) {
        return false;
    }
    !matches!(
        label(record, SESSION_LABEL),
        Some(session) if !session.is_empty() && session != placement.session
    )
}

/// herdr-app adopts terminals labelled with a space, and this server places the terminals it
/// starts itself, so both are in flux at first.
fn needs_grace(record: &Value, session: &str) -> bool {
    label(record, SPACE_LABEL).is_some_and(|space| !space.is_empty())
        || label(record, SESSION_LABEL) == Some(session)
}

fn text(record: &Value, key: &str) -> Option<String> {
    record
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn info(record: &Value, address: &str) -> UnplacedTerminalInfo {
    let foreground = record.get("foreground").filter(|value| value.is_object());
    let program = foreground
        .and_then(|foreground| text(foreground, "name"))
        .or_else(|| {
            record
                .get("argv")
                .and_then(Value::as_array)
                .and_then(|argv| argv.first())
                .and_then(Value::as_str)
                .map(|program| program.rsplit('/').next().unwrap_or(program).to_owned())
        });
    let labels = record
        .get("labels")
        .and_then(Value::as_object)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let pid = record
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());
    UnplacedTerminalInfo {
        address: address.to_owned(),
        name: text(record, "name"),
        title: text(record, "title"),
        cwd: foreground
            .and_then(|foreground| text(foreground, "cwd"))
            .or_else(|| text(record, "cwd")),
        program,
        pid,
        lost: pid.is_none(),
        status: record
            .get("status")
            .and_then(|status| text(status, "state")),
        labels,
        created_ms: record.get("created_ms").and_then(Value::as_u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OURS: &str = "/data/herdr";

    fn terminal(address: &str, labels: Value) -> Value {
        json!({"address": address, "state": "live", "pid": 42, "argv": ["/bin/zsh", "-l"],
               "cwd": "/start", "name": null, "title": "", "created_ms": 1,
               "foreground": {"pid": 43, "name": "claude", "argv": ["claude"], "cwd": "/work"},
               "status": {"state": "working"}, "labels": labels})
    }

    struct World {
        placed: HashSet<String>,
        attached: HashSet<String>,
    }

    impl World {
        fn new() -> Self {
            Self {
                placed: HashSet::new(),
                attached: HashSet::new(),
            }
        }

        fn placement(&self) -> Placement<'_> {
            Placement {
                placed: &self.placed,
                attached: &self.attached,
                session: OURS,
            }
        }
    }

    fn addresses(set: &UnplacedSet) -> Vec<&str> {
        set.visible().iter().map(|t| t.address.as_str()).collect()
    }

    #[test]
    fn an_unlabelled_terminal_is_listed_at_once_with_what_it_runs() {
        let world = World::new();
        let mut set = UnplacedSet::default();
        let now = Instant::now();
        assert!(set.update(
            vec![terminal("t1", json!({"role": "x"}))],
            &world.placement(),
            now
        ));
        assert_eq!(addresses(&set), ["t1"]);
        let info = &set.visible()[0];
        assert_eq!(info.program.as_deref(), Some("claude"));
        assert_eq!(info.cwd.as_deref(), Some("/work"));
        assert_eq!(info.status.as_deref(), Some("working"));
        assert_eq!(info.title, None);
        assert_eq!(info.pid, Some(42));
        assert!(!info.lost);
        assert_eq!(info.labels.get("role").map(String::as_str), Some("x"));
        assert_eq!(set.revision(), 1);
        assert!(!set.update(
            vec![terminal("t1", json!({"role": "x"}))],
            &world.placement(),
            now
        ));
        assert_eq!(set.revision(), 1, "an unchanged list keeps its revision");
    }

    #[test]
    fn placing_a_terminal_removes_it_and_its_exit_too() {
        let mut world = World::new();
        let mut set = UnplacedSet::default();
        let now = Instant::now();
        let listing = vec![terminal("t1", json!({})), terminal("t2", json!({}))];
        set.update(listing.clone(), &world.placement(), now);
        assert_eq!(addresses(&set), ["t1", "t2"]);

        world.placed.insert("t1".into());
        assert!(set.refresh(&world.placement(), now));
        assert_eq!(addresses(&set), ["t2"]);

        let mut finished = terminal("t2", json!({}));
        finished["state"] = json!("finished");
        set.update(vec![listing[0].clone(), finished], &world.placement(), now);
        assert!(set.visible().is_empty());
        set.update(Vec::new(), &world.placement(), now);
        assert!(set.visible().is_empty());
    }

    #[test]
    fn other_sessions_machines_and_attached_terminals_are_left_out() {
        let mut world = World::new();
        world.attached.insert("t3".into());
        let mut set = UnplacedSet::default();
        set.update(
            vec![
                terminal("t1", json!({"herdr.session": "/other/herdr"})),
                terminal("box/t2", json!({})),
                terminal("t3", json!({})),
                terminal("t4", json!({"herdr.session": ""})),
            ],
            &world.placement(),
            Instant::now(),
        );
        assert_eq!(addresses(&set), ["t4"]);
    }

    #[test]
    fn terminals_about_to_be_adopted_wait_out_the_grace_period() {
        let mut world = World::new();
        let mut set = UnplacedSet::default();
        let start = Instant::now();
        let listing = vec![
            terminal("t1", json!({"herdr.space": "s1", "herdr.tab": "tb1"})),
            terminal("t2", json!({"herdr.session": OURS, "herdr.terminal": "hk"})),
            terminal("t3", json!({"herdr.space": ""})),
        ];
        set.update(listing.clone(), &world.placement(), start);
        assert_eq!(addresses(&set), ["t3"], "an empty space label is no claim");
        assert!(set.has_waiting());

        set.update(
            listing.clone(),
            &world.placement(),
            start + Duration::from_secs(1),
        );
        assert_eq!(
            addresses(&set),
            ["t3"],
            "the first sighting counts, not the latest"
        );

        // herdr-app adopted t1 meanwhile; t2 stayed unclaimed.
        world.placed.insert("t1".into());
        assert!(set.refresh(&world.placement(), start + PLACEMENT_GRACE));
        assert_eq!(addresses(&set), ["t2", "t3"]);

        // Placed then parked again: the grace starts over.
        world.placed.remove("t1");
        set.refresh(&world.placement(), start + PLACEMENT_GRACE);
        assert_eq!(addresses(&set), ["t2", "t3"]);
        set.refresh(
            &world.placement(),
            start + PLACEMENT_GRACE + PLACEMENT_GRACE,
        );
        assert_eq!(addresses(&set), ["t1", "t2", "t3"]);
    }

    #[test]
    fn a_lost_terminal_and_a_bare_record_still_describe_themselves() {
        let world = World::new();
        let mut set = UnplacedSet::default();
        let lost = json!({"address": "t9", "state": "live", "pid": null, "argv": ["/usr/bin/python3", "x.py"],
                          "cwd": "/srv", "name": "worker", "foreground": null, "labels": {}});
        set.update(vec![lost], &world.placement(), Instant::now());
        let info = &set.visible()[0];
        assert!(info.lost);
        assert_eq!(info.name.as_deref(), Some("worker"));
        assert_eq!(info.program.as_deref(), Some("python3"));
        assert_eq!(info.cwd.as_deref(), Some("/srv"));
        assert_eq!(info.status, None);
    }

    #[test]
    fn clearing_hides_everything_once() {
        let world = World::new();
        let mut set = UnplacedSet::default();
        set.update(
            vec![terminal("t1", json!({}))],
            &world.placement(),
            Instant::now(),
        );
        assert!(set.clear());
        assert!(set.visible().is_empty());
        assert!(!set.clear());
    }
}
