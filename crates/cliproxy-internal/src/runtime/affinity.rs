//! Session-to-credential bindings with alias groups (Go sdk/cliproxy/auth/session_cache.go).
//!
//! A group binds several session keys (a session and its parent or conversation alias)
//! to one credential with one deadline. Refreshing any key refreshes the group; a failed
//! key leaves the group alone and only drops itself.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

/// `(provider scope, canonical model, session ID)`: Go `provider::session::model`.
pub type Key = (String, String, String);

const MAX_ENTRIES: usize = 65536;
const MAX_STABLE_ALIASES: usize = 64;

/// Who made a binding: the caller scope (only its own children inherit the binding)
/// and, for a Codex request, its `codex:<thread>`, by which a Guardian reviewer names it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owner {
    pub caller: String,
    pub thread: Option<String>,
}

struct Group {
    auth: String,
    owner: Owner,
    deadline: Instant,
    aliases: Vec<Key>,
}

impl Group {
    /// The sessions [`Cache::latest`] finds this group by: its aliases' and its thread.
    fn sessions(&self) -> impl Iterator<Item = &String> {
        self.aliases.iter().map(|a| &a.2).chain(self.owner.thread.iter())
    }

    /// The canonical model of the group's keys: a group binds keys of one model.
    fn model(&self) -> &str {
        &self.aliases[0].1
    }
}

#[derive(Default)]
pub struct Cache {
    entries: HashMap<Key, u64>,
    /// Groups in creation order: the smallest ID is evicted first.
    groups: BTreeMap<u64, Group>,
    /// Group ID by its first alias (Go keys groups by primary alias).
    primaries: HashMap<Key, u64>,
    /// Group IDs by each of their sessions ([`Group::sessions`]), across scopes and
    /// models ([`Self::latest`]).
    sessions: HashMap<String, Vec<u64>>,
    next: u64,
    /// Next expired-group sweep (Go's cleanup loop runs every ttl/2).
    sweep_at: Option<Instant>,
}

impl Cache {
    fn live(&self, key: &Key, now: Instant) -> Option<(u64, &Group)> {
        let id = *self.entries.get(key)?;
        let group = self.groups.get(&id)?;
        (now < group.deadline).then_some((id, group))
    }

    /// Go `Get`: the bound credential, without refreshing.
    pub fn get(&mut self, key: &Key, now: Instant) -> Option<String> {
        let id = *self.entries.get(key)?;
        match self.live(key, now) {
            Some((_, group)) => Some(group.auth.clone()),
            None => {
                self.remove(id);
                None
            }
        }
    }

    /// Go `GetAndRefresh`: the bound credential, extending its group.
    pub fn get_and_refresh(&mut self, key: &Key, now: Instant, ttl: Duration) -> Option<String> {
        let id = *self.entries.get(key)?;
        let Some((_, group)) = self.live(key, now) else {
            self.remove(id);
            return None;
        };
        let (auth, owner) = (group.auth.clone(), group.owner.clone());
        let aliases = compact(merge(vec![key.clone()], &group.aliases));
        self.replace(&auth, &owner, now + ttl, aliases, &[id]);
        Some(auth)
    }

    /// The credential `key` is bound to when `caller` made that binding, without
    /// refreshing: what a child of `caller` may inherit from its parent's key.
    pub fn get_for(&mut self, key: &Key, caller: &str, now: Instant) -> Option<String> {
        let auth = self.get(key, now)?;
        let group = self.groups.get(self.entries.get(key)?)?;
        (group.owner.caller == caller).then_some(auth)
    }

    /// The credential of the newest live binding of `session` (an alias's session or the
    /// binding request's thread, on any scope and model) that `caller` made and
    /// `eligible` accepts, without refreshing it. Cost: the session's own groups.
    pub fn latest(&self, session: &str, caller: &str, now: Instant, eligible: impl Fn(&str) -> bool) -> Option<String> {
        self.sessions
            .get(session)?
            .iter()
            .filter_map(|id| Some((*id, self.groups.get(id)?)))
            .filter(|(_, g)| now < g.deadline && g.owner.caller == caller && eligible(&g.auth))
            .max_by_key(|(id, _)| *id)
            .map(|(_, g)| g.auth.clone())
    }

    /// Go `SetAliases`: binds `keys` (and the live groups they belong to) to `auth` for
    /// `owner`.
    pub fn bind(&mut self, auth: &str, owner: &Owner, keys: &[Key], now: Instant, ttl: Duration) {
        let mut aliases = merge(Vec::new(), keys);
        let mut previous = Vec::new();
        for key in keys {
            let Some(&id) = self.entries.get(key) else {
                continue;
            };
            match self.live(key, now) {
                Some((_, group)) => {
                    aliases = merge(aliases, &group.aliases);
                    previous.push(id);
                }
                None => self.remove(id),
            }
        }
        let aliases = compact(aliases);
        if !aliases.is_empty() {
            self.replace(auth, owner, now + ttl, aliases, &previous);
        }
    }

    /// Go `Touch`: refreshes `key`'s group if it is still bound to `auth`.
    pub fn touch(&mut self, key: &Key, auth: &str, now: Instant, ttl: Duration) {
        let Some((id, group)) = self.live(key, now) else {
            return;
        };
        if group.auth != auth {
            return;
        }
        let owner = group.owner.clone();
        let aliases = compact(merge(vec![key.clone()], &group.aliases));
        self.replace(auth, &owner, now + ttl, aliases, &[id]);
    }

    /// Go `CompareAndDelete`: drops `key` from its group if bound to `auth`.
    pub fn compare_and_delete(&mut self, key: &Key, auth: &str) {
        let Some(&id) = self.entries.get(key) else {
            return;
        };
        let Some(group) = self.groups.get(&id) else {
            return;
        };
        if group.auth != auth {
            return;
        }
        let (deadline, owner) = (group.deadline, group.owner.clone());
        let surviving: Vec<Key> = group.aliases.iter().filter(|a| *a != key).cloned().collect();
        self.remove(id);
        if !surviving.is_empty() {
            self.replace(auth, &owner, deadline, surviving, &[]);
        }
    }

    /// Go `InvalidateAuth`: removes every group bound to `auth`; returns how many were
    /// live at `now`.
    pub fn invalidate(&mut self, auth: &str, now: Instant) -> usize {
        let ids: Vec<u64> = self
            .groups
            .iter()
            .filter(|(_, g)| g.auth == auth)
            .map(|(id, _)| *id)
            .collect();
        self.remove_counting(ids, now)
    }

    /// Operator release (#254): removes every group that has one of `sessions` as an
    /// alias, on any scope, model or caller, with the group's other aliases. A group
    /// found only by its owner's thread, or a subagent's or fork's own group (which names
    /// only its own session), stays. Returns how many were live at `now`. Cost: the
    /// sessions' own groups.
    pub fn release(&mut self, sessions: &[String], now: Instant) -> usize {
        let mut ids: Vec<u64> = sessions
            .iter()
            .filter_map(|session| Some((session, self.sessions.get(session)?)))
            .flat_map(|(session, ids)| {
                ids.iter()
                    .copied()
                    .filter(|id| self.groups[id].aliases.iter().any(|a| a.2 == *session))
            })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        self.remove_counting(ids, now)
    }

    fn remove_counting(&mut self, ids: Vec<u64>, now: Instant) -> usize {
        let live = ids.iter().filter(|id| now < self.groups[*id].deadline).count();
        ids.into_iter().for_each(|id| self.remove(id));
        live
    }

    /// Drops expired groups at most every `ttl / 2`.
    pub fn sweep(&mut self, now: Instant, ttl: Duration) {
        if self.sweep_at.is_some_and(|at| now < at) {
            return;
        }
        self.sweep_at = Some(now + (ttl / 2).max(Duration::from_millis(1)));
        let expired: Vec<u64> = self
            .groups
            .iter()
            .filter(|(_, g)| now >= g.deadline)
            .map(|(id, _)| *id)
            .collect();
        expired.into_iter().for_each(|id| self.remove(id));
    }

    /// Removes the groups `keep` rejects, by credential and canonical model.
    pub fn retain(&mut self, keep: impl Fn(&str, &str) -> bool) {
        let ids: Vec<u64> = self
            .groups
            .iter()
            .filter(|(_, g)| !keep(&g.auth, g.model()))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter().for_each(|id| self.remove(id));
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.sessions.is_empty()
    }

    fn remove(&mut self, id: u64) {
        let Some(group) = self.groups.remove(&id) else {
            return;
        };
        if self.primaries.get(&group.aliases[0]) == Some(&id) {
            self.primaries.remove(&group.aliases[0]);
        }
        for alias in &group.aliases {
            if self.entries.get(alias) == Some(&id) {
                self.entries.remove(alias);
            }
        }
        for session in group.sessions() {
            if let Some(ids) = self.sessions.get_mut(session) {
                ids.retain(|g| *g != id);
                if ids.is_empty() {
                    self.sessions.remove(session);
                }
            }
        }
    }

    /// Go `replaceAliasGroupsLocked`.
    fn replace(&mut self, auth: &str, owner: &Owner, deadline: Instant, aliases: Vec<Key>, previous: &[u64]) {
        previous.iter().for_each(|id| self.remove(*id));
        if let Some(&existing) = self.primaries.get(&aliases[0]) {
            self.remove(existing);
        }
        let id = self.next;
        self.next += 1;
        for alias in &aliases {
            self.entries.insert(alias.clone(), id);
        }
        self.primaries.insert(aliases[0].clone(), id);
        let group = Group {
            auth: auth.to_owned(),
            owner: owner.clone(),
            deadline,
            aliases,
        };
        for session in group.sessions() {
            let ids = self.sessions.entry(session.clone()).or_default();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        self.groups.insert(id, group);
        while self.entries.len() > MAX_ENTRIES {
            let Some(oldest) = self.groups.keys().next().copied() else {
                break;
            };
            self.remove(oldest);
        }
    }
}

/// Go `mergeSessionAliases`: order-preserving union without empty sessions.
fn merge(mut out: Vec<Key>, more: &[Key]) -> Vec<Key> {
    let mut deduped: Vec<Key> = Vec::with_capacity(out.len() + more.len());
    for key in out.drain(..).chain(more.iter().cloned()) {
        if !key.2.is_empty() && !deduped.contains(&key) {
            deduped.push(key);
        }
    }
    deduped
}

/// Go `compactSessionAliases`: one prompt-cache alias and at most 64 others.
fn compact(aliases: Vec<Key>) -> Vec<Key> {
    let mut prompt_cache = false;
    let mut stable = 0;
    aliases
        .into_iter()
        .filter(|key| {
            if key.2.starts_with("pck:") {
                !std::mem::replace(&mut prompt_cache, true)
            } else {
                stable += 1;
                stable <= MAX_STABLE_ALIASES
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(session: &str) -> Key {
        ("claude".into(), "m".into(), session.into())
    }

    #[test]
    fn latest_finds_a_sessions_newest_binding_by_caller_and_cleans_up() {
        let ttl = Duration::from_secs(10);
        let t0 = Instant::now();
        let on = |model: &str| ("claude".to_owned(), model.to_owned(), "parent".to_owned());
        let mut cache = Cache::default();
        let owner = |caller: &str| Owner {
            caller: caller.into(),
            thread: None,
        };
        cache.bind("a", &owner("me"), &[on("m1")], t0, ttl);
        cache.bind("b", &owner("me"), &[on("m2")], t0, ttl);
        cache.bind("c", &owner("other"), &[on("m3")], t0, ttl);
        // A named agent's binding is found by its thread too.
        let worker = Owner {
            caller: "me".into(),
            thread: Some("worker-thread".into()),
        };
        cache.bind(
            "d",
            &worker,
            &[("claude".into(), "m1".into(), "root:agent:worker".into())],
            t0,
            ttl,
        );
        assert_eq!(cache.latest("worker-thread", "me", t0, |_| true).as_deref(), Some("d"));
        assert_eq!(cache.latest("worker-thread", "other", t0, |_| true), None);
        cache.invalidate("d", t0);
        let any = |_: &str| true;
        assert_eq!(cache.latest("parent", "me", t0, any).as_deref(), Some("b"));
        assert_eq!(cache.latest("parent", "me", t0, |id| id != "b").as_deref(), Some("a"));
        assert_eq!(cache.latest("parent", "other", t0, any).as_deref(), Some("c"));
        assert_eq!(cache.latest("parent", "nobody", t0, any), None);
        assert_eq!(cache.latest("parent", "me", t0 + ttl, any), None, "expired");
        assert_eq!(cache.get_for(&on("m1"), "me", t0).as_deref(), Some("a"));
        assert_eq!(cache.get_for(&on("m1"), "other", t0), None);
        // A touch keeps the caller.
        cache.touch(&on("m1"), "a", t0, ttl);
        assert_eq!(cache.get_for(&on("m1"), "me", t0).as_deref(), Some("a"));
        cache.invalidate("a", t0);
        cache.invalidate("b", t0);
        cache.sweep(t0 + ttl, ttl);
        assert!(cache.is_empty(), "no session index left behind");
    }

    #[test]
    fn groups_refresh_together_and_failures_drop_only_their_key() {
        let ttl = Duration::from_secs(10);
        let t0 = Instant::now();
        let mut cache = Cache::default();
        cache.bind("a", &Owner::default(), &[key("pck:1"), key("conv:1")], t0, ttl);
        // Refreshing one alias extends the whole group.
        let t1 = t0 + Duration::from_secs(8);
        assert_eq!(cache.get_and_refresh(&key("pck:1"), t1, ttl).as_deref(), Some("a"));
        let t2 = t0 + Duration::from_secs(15);
        assert_eq!(cache.get(&key("conv:1"), t2).as_deref(), Some("a"));
        // A failure on the parent alias leaves the child bound, same deadline.
        cache.compare_and_delete(&key("conv:1"), "a");
        assert_eq!(cache.get(&key("conv:1"), t2), None);
        assert_eq!(cache.get(&key("pck:1"), t2).as_deref(), Some("a"));
        assert_eq!(cache.get(&key("pck:1"), t1 + ttl), None, "deadline kept, not refreshed");
        // A different credential's failure changes nothing.
        cache.bind("a", &Owner::default(), &[key("s")], t0, ttl);
        cache.compare_and_delete(&key("s"), "b");
        assert_eq!(cache.get(&key("s"), t0).as_deref(), Some("a"));
        // Touch only refreshes the current owner.
        cache.touch(&key("s"), "b", t0 + Duration::from_secs(9), ttl);
        assert_eq!(cache.get(&key("s"), t0 + Duration::from_secs(11)), None);
    }

    #[test]
    fn binding_merges_existing_groups_and_keeps_one_prompt_cache_alias() {
        let ttl = Duration::from_secs(10);
        let t0 = Instant::now();
        let mut cache = Cache::default();
        cache.bind("a", &Owner::default(), &[key("pck:1"), key("conv:1")], t0, ttl);
        // A new prompt-cache key on the same conversation joins the group; the older
        // prompt-cache alias is compacted away.
        cache.bind("b", &Owner::default(), &[key("pck:2"), key("conv:1")], t0, ttl);
        assert_eq!(cache.get(&key("pck:2"), t0).as_deref(), Some("b"));
        assert_eq!(cache.get(&key("conv:1"), t0).as_deref(), Some("b"));
        assert_eq!(cache.get(&key("pck:1"), t0), None);
        cache.invalidate("b", t0);
        assert!(cache.is_empty());
    }

    /// #254: a release finds groups by alias on any scope, model or caller, removes their
    /// other aliases, and leaves groups that name the session only as their thread or as
    /// a subagent's parent. Only live groups count.
    #[test]
    fn release_removes_groups_by_alias_only() {
        let ttl = Duration::from_secs(10);
        let t0 = Instant::now();
        let mut cache = Cache::default();
        let on = |model: &str, session: &str| ("codex".to_owned(), model.to_owned(), session.to_owned());
        let owner = |caller: &str, thread: Option<&str>| Owner {
            caller: caller.into(),
            thread: thread.map(Into::into),
        };
        cache.bind("a", &owner("me", None), &[key("pck:1"), key("conv:1")], t0, ttl);
        cache.bind("b", &owner("other", None), &[on("m2", "conv:1")], t0, ttl);
        cache.bind("c", &owner("me", Some("conv:1")), &[on("m3", "codex:t")], t0, ttl);
        cache.bind("d", &owner("me", None), &[key("conv:1:agent:x")], t0, ttl);
        cache.bind("e", &owner("me", None), &[key("old")], t0 - ttl, ttl);
        assert_eq!(cache.release(&["conv:1".into(), "missing".into()], t0), 2);
        assert_eq!(cache.get(&key("pck:1"), t0), None, "its alias went with it");
        assert_eq!(cache.get(&on("m2", "conv:1"), t0), None);
        assert_eq!(cache.get(&on("m3", "codex:t"), t0).as_deref(), Some("c"), "thread only");
        assert_eq!(cache.get(&key("conv:1:agent:x"), t0).as_deref(), Some("d"));
        assert_eq!(cache.release(&["conv:1".into()], t0), 0, "idempotent");
        assert_eq!(cache.release(&["old".into()], t0), 0, "expired, not counted");
        assert_eq!(cache.invalidate("c", t0), 1);
        assert_eq!(cache.release(&["conv:1:agent:x".into()], t0), 1);
        assert!(cache.is_empty());
    }

    #[test]
    fn eviction_drops_oldest_groups_past_capacity() {
        let ttl = Duration::from_secs(10);
        let t0 = Instant::now();
        let mut cache = Cache::default();
        for i in 0..=MAX_ENTRIES {
            cache.bind("a", &Owner::default(), &[key(&format!("s{i}"))], t0, ttl);
        }
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert_eq!(cache.get(&key("s0"), t0), None);
        assert_eq!(cache.get(&key("s1"), t0).as_deref(), Some("a"));
    }
}
