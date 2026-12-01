use std::collections::{BTreeMap, BTreeSet};

use dyna_session_contracts::SessionTreeNode;

use crate::host::HostError;
use crate::models::{
    CLIENT_ID_LIMIT, DoneGoalReq, GOAL_DETAIL_LIMIT, GOAL_ITEM_TEXT_LIMIT, GOAL_JOURNAL_LIMIT,
    GOAL_LIST_LIMIT, GOAL_TEXT_LIMIT, GoalItem, GoalItemState, GoalJournalEntry, GoalOrigin,
    GoalRecord, GoalState, ItemGoalReq, JournalGoalRes, RoomGoals, SetGoalReq,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Caller {
    Owner,
    Session(String),
}

impl Caller {
    pub(crate) fn session_id(&self) -> Option<&str> {
        match self {
            Self::Owner => None,
            Self::Session(id) => Some(id.as_str()),
        }
    }
}

pub(crate) struct TreeSnapshot {
    pub nodes: BTreeMap<String, SessionTreeNode>,
}

impl TreeSnapshot {
    pub(crate) fn root(&self) -> Option<&str> {
        self.nodes
            .values()
            .find(|n| n.parent_id.as_deref().is_none_or(str::is_empty))
            .map(|n| n.session_id.as_str())
    }

    pub(crate) fn is_root(&self, session_id: &str) -> bool {
        self.nodes
            .get(session_id)
            .is_some_and(|n| n.parent_id.as_deref().is_none_or(str::is_empty))
    }

    fn holds_goals(&self, session_id: &str) -> bool {
        self.nodes
            .get(session_id)
            .is_some_and(|n| n.parent_id.as_deref().is_some_and(|p| !p.is_empty()))
    }

    fn above(&self, ancestor: &str, descendant: &str) -> bool {
        self.nodes
            .get(descendant)
            .is_some_and(|n| n.ancestors.iter().any(|a| a == ancestor))
    }

    fn can_tend(&self, actor: &Caller, holder: Option<&str>) -> bool {
        let holder = holder.filter(|s| !s.is_empty());
        match actor {
            Caller::Owner => true,
            Caller::Session(session) => match holder {
                None => self.is_root(session),
                Some(h) => session == h || self.above(session, h),
            },
        }
    }

    pub(crate) fn check_tend(
        &self,
        actor: &Caller,
        holder: Option<&str>,
    ) -> Result<(), HostError> {
        if self.can_tend(actor, holder) {
            return Ok(());
        }
        Err(HostError::new(
            "forbidden",
            "caller cannot tend this goal",
        ))
    }

    pub(crate) fn check_assign(
        &self,
        actor: &Caller,
        target: &str,
    ) -> Result<(), HostError> {
        if !self.nodes.contains_key(target) {
            return Err(HostError::new(
                "session_not_found",
                format!("session '{target}' is not in the session tree"),
            ));
        }
        if !self.holds_goals(target) {
            return Err(HostError::new("invalid_input", "root holds no goals"));
        }
        self.check_tend(actor, Some(target))
    }
}

pub(crate) struct OpCtx<'a> {
    pub tree: Option<&'a TreeSnapshot>,
    pub actor: &'a Caller,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HoldAction {
    None,
    Hold {
        session: String,
        goal_id: String,
        label: String,
    },
    Progress {
        session: String,
        goal_id: String,
        label: String,
    },
    Reassign {
        old_session: String,
        new_session: String,
        goal_id: String,
        label: String,
    },
}

pub(crate) struct SetOutcome {
    pub goal: GoalRecord,
    pub hold_action: HoldAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TransferAction {
    None,
    Release {
        session: String,
        goal_id: String,
    },
    Folded {
        session: String,
        folded_goal_id: String,
        parent_goal_id: String,
    },
}

pub(crate) fn validate_non_empty(
    raw: Option<&str>,
    limit: usize,
    field: &str,
) -> Result<String, HostError> {
    let trimmed = raw.map(str::trim).unwrap_or_default();
    if trimmed.is_empty() {
        return Err(HostError::new(
            "invalid_input",
            format!("{field} is required"),
        ));
    }
    if trimmed.chars().count() > limit {
        return Err(HostError::new(
            "invalid_input",
            format!("{field} exceeds {limit} characters"),
        ));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_client_id(raw: Option<&str>) -> Result<Option<String>, HostError> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if val.chars().count() > CLIENT_ID_LIMIT {
        return Err(HostError::new(
            "invalid_input",
            format!("client_id exceeds {CLIENT_ID_LIMIT} characters"),
        ));
    }
    Ok(Some(val.to_owned()))
}

pub(crate) fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

pub(crate) fn resolve_goal_index(
    goals: &[GoalRecord],
    requested: Option<&str>,
    actor: &Caller,
) -> Result<usize, HostError> {
    if let Some(gid) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return goals
            .iter()
            .position(|g| g.id == gid)
            .ok_or_else(|| HostError::new("not_found", format!("goal '{gid}' not found")));
    }
    if let Some(sid) = actor.session_id() {
        return goals
            .iter()
            .position(|g| g.state == GoalState::Active && g.session.as_deref() == Some(sid))
            .ok_or_else(|| {
                HostError::new("not_found", "you hold no goal, so name one")
            });
    }
    Err(HostError::new("invalid_input", "goal id is required"))
}

pub(crate) fn ended_goal_error(
    goals: &[GoalRecord],
    target: &GoalRecord,
    actor: &Caller,
) -> HostError {
    if target.state == GoalState::Dropped && !target.folded_goal.is_empty() {
        return HostError::new(
            "goal_ended",
            format!(
                "goal '{}' was folded into {} item #{}",
                target.id, target.folded_goal, target.folded_item
            ),
        );
    }
    let state_name = match target.state {
        GoalState::Done => "done",
        GoalState::Dropped => "dropped",
        GoalState::Active => "active",
    };
    let active_hint = actor
        .session_id()
        .and_then(|sid| {
            goals
                .iter()
                .find(|g| g.state == GoalState::Active && g.session.as_deref() == Some(sid))
        })
        .map(|g| format!("; your active goal is {}", g.id))
        .unwrap_or_default();
    HostError::new(
        "goal_ended",
        format!("goal '{}' is already {state_name}{active_hint}", target.id),
    )
}

fn ensure_no_active_goal(
    goals: &[GoalRecord],
    session: &str,
    skip_id: Option<&str>,
) -> Result<(), HostError> {
    if let Some(existing) = goals.iter().find(|g| {
        g.state == GoalState::Active
            && g.session.as_deref() == Some(session)
            && skip_id != Some(g.id.as_str())
    }) {
        return Err(HostError::new(
            "already_exists",
            format!("session '{session}' already holds active goal '{}'", existing.id),
        ));
    }
    Ok(())
}

pub(crate) fn apply_set(
    room: &mut RoomGoals,
    req: &SetGoalReq,
    ctx: &OpCtx<'_>,
    origin: Option<GoalOrigin>,
) -> Result<SetOutcome, HostError> {
    if req.goal.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        return apply_set_edit(room, req, ctx);
    }
    let text = validate_non_empty(req.text.as_deref(), GOAL_TEXT_LIMIT, "text")?;
    let done_when = validate_non_empty(req.done_when.as_deref(), GOAL_TEXT_LIMIT, "done_when")?;
    let target = req
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| ctx.actor.session_id())
        .ok_or_else(|| HostError::new("invalid_input", "session is required"))?
        .to_owned();
    if let Some(tree) = ctx.tree {
        tree.check_assign(ctx.actor, &target)?;
    }
    ensure_no_active_goal(&room.goals, &target, None)?;
    room.next_number = room.next_number.saturating_add(1);
    let number = room.next_number;
    let id = format!("g{number}");
    let goal = GoalRecord {
        id: id.clone(),
        number,
        room_id: req.room_id.clone(),
        session: Some(target.clone()),
        text: text.clone(),
        done_when,
        state: GoalState::Active,
        summary: String::new(),
        folded_goal: String::new(),
        folded_item: 0,
        items: Vec::new(),
        created_at_ms: ctx.now_ms,
        updated_at_ms: ctx.now_ms,
        ended_at_ms: None,
        origin,
    };
    room.goals.push(goal.clone());
    Ok(SetOutcome {
        goal,
        hold_action: HoldAction::Hold {
            session: target,
            goal_id: id,
            label: text,
        },
    })
}

fn apply_set_edit(
    room: &mut RoomGoals,
    req: &SetGoalReq,
    ctx: &OpCtx<'_>,
) -> Result<SetOutcome, HostError> {
    let idx = resolve_goal_index(&room.goals, req.goal.as_deref(), ctx.actor)?;
    if room.goals[idx].state != GoalState::Active {
        return Err(ended_goal_error(&room.goals, &room.goals[idx], ctx.actor));
    }
    if let Some(tree) = ctx.tree {
        tree.check_tend(ctx.actor, room.goals[idx].session.as_deref())?;
    }
    let new_text = match req.text.as_deref() {
        Some(t) => Some(validate_non_empty(Some(t), GOAL_TEXT_LIMIT, "text")?),
        None => None,
    };
    let new_done_when = match req.done_when.as_deref() {
        Some(d) => Some(validate_non_empty(Some(d), GOAL_TEXT_LIMIT, "done_when")?),
        None => None,
    };
    let new_session = req
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref target) = new_session {
        if let Some(tree) = ctx.tree {
            tree.check_assign(ctx.actor, target)?;
        }
        ensure_no_active_goal(&room.goals, target, Some(&room.goals[idx].id))?;
    }
    let goal = &mut room.goals[idx];
    let old_session = goal.session.clone();
    let text_changed = new_text.as_ref().is_some_and(|t| t != &goal.text);
    if let Some(t) = new_text {
        goal.text = t;
    }
    if let Some(d) = new_done_when {
        goal.done_when = d;
    }
    let hold_action = compute_edit_hold_action(goal, old_session, new_session, text_changed);
    goal.updated_at_ms = ctx.now_ms;
    Ok(SetOutcome {
        goal: goal.clone(),
        hold_action,
    })
}

fn compute_edit_hold_action(
    goal: &mut GoalRecord,
    old_session: Option<String>,
    new_session: Option<String>,
    text_changed: bool,
) -> HoldAction {
    if let Some(target) = new_session
        && old_session.as_deref() != Some(target.as_str())
    {
        goal.session = Some(target.clone());
        return match old_session {
            Some(old) => HoldAction::Reassign {
                old_session: old,
                new_session: target,
                goal_id: goal.id.clone(),
                label: goal.text.clone(),
            },
            None => HoldAction::Hold {
                session: target,
                goal_id: goal.id.clone(),
                label: goal.text.clone(),
            },
        };
    }
    if text_changed && let Some(holder) = goal.session.clone() {
        return HoldAction::Progress {
            session: holder,
            goal_id: goal.id.clone(),
            label: goal.text.clone(),
        };
    }
    HoldAction::None
}

pub(crate) fn apply_item(
    room: &mut RoomGoals,
    req: &ItemGoalReq,
    ctx: &OpCtx<'_>,
) -> Result<(GoalItem, Option<(String, String)>), HostError> {
    let idx = resolve_goal_index(&room.goals, req.goal.as_deref(), ctx.actor)?;
    if room.goals[idx].state != GoalState::Active {
        return Err(ended_goal_error(&room.goals, &room.goals[idx], ctx.actor));
    }
    if let Some(tree) = ctx.tree {
        tree.check_tend(ctx.actor, room.goals[idx].session.as_deref())?;
    }
    let goal = &mut room.goals[idx];
    let item = match req.item {
        None => add_goal_item(goal, req)?,
        Some(num) => update_goal_item(goal, num, req)?,
    };
    goal.updated_at_ms = ctx.now_ms;
    let progress = goal.session.clone().map(|s| (s, goal.id.clone()));
    Ok((item, progress))
}

fn add_goal_item(goal: &mut GoalRecord, req: &ItemGoalReq) -> Result<GoalItem, HostError> {
    let text = validate_non_empty(req.text.as_deref(), GOAL_ITEM_TEXT_LIMIT, "text")?;
    let parent = req.parent.unwrap_or(0);
    let state = req.state.unwrap_or(GoalItemState::Open);
    if parent > 0 {
        let Some(p_idx) = goal.items.iter().position(|i| i.number == parent) else {
            return Err(HostError::new(
                "not_found",
                format!("parent item #{parent} not found"),
            ));
        };
        if goal.items[p_idx].parent != 0 {
            return Err(HostError::new(
                "invalid_input",
                "subtasks can only nest one level deep",
            ));
        }
        if state == GoalItemState::Open && goal.items[p_idx].state != GoalItemState::Open {
            goal.items[p_idx].state = GoalItemState::Open;
        }
    }
    let number = goal.items.iter().map(|i| i.number).max().unwrap_or(0) + 1;
    let item = GoalItem {
        number,
        parent,
        text,
        state,
    };
    goal.items.push(item.clone());
    Ok(item)
}

fn update_goal_item(
    goal: &mut GoalRecord,
    number: u32,
    req: &ItemGoalReq,
) -> Result<GoalItem, HostError> {
    if req.parent.is_some() {
        return Err(HostError::new(
            "invalid_input",
            "parent can only be set when adding an item",
        ));
    }
    if req.text.is_none() && req.state.is_none() {
        return Err(HostError::new(
            "invalid_input",
            "text or state is required when updating an item",
        ));
    }
    let Some(idx) = goal.items.iter().position(|i| i.number == number) else {
        return Err(HostError::new("not_found", format!("item #{number} not found")));
    };
    if let Some(t) = req.text.as_deref() {
        goal.items[idx].text = validate_non_empty(Some(t), GOAL_ITEM_TEXT_LIMIT, "text")?;
    }
    if let Some(new_state) = req.state {
        apply_item_state_change(goal, idx, number, new_state)?;
    }
    Ok(goal.items[idx].clone())
}

fn apply_item_state_change(
    goal: &mut GoalRecord,
    idx: usize,
    number: u32,
    new_state: GoalItemState,
) -> Result<(), HostError> {
    if new_state == GoalItemState::Done
        && goal
            .items
            .iter()
            .any(|i| i.parent == number && i.state == GoalItemState::Open)
    {
        return Err(HostError::new(
            "invalid_input",
            format!("item #{number} has open subtasks"),
        ));
    }
    let parent = goal.items[idx].parent;
    goal.items[idx].state = new_state;
    if new_state == GoalItemState::Open
        && parent > 0
        && let Some(p) = goal.items.iter_mut().find(|i| i.number == parent)
        && p.state != GoalItemState::Open
    {
        p.state = GoalItemState::Open;
    }
    if new_state == GoalItemState::Dropped {
        for child in &mut goal.items {
            if child.parent == number && child.state == GoalItemState::Open {
                child.state = GoalItemState::Dropped;
            }
        }
    }
    Ok(())
}

pub(crate) fn apply_done(
    room: &mut RoomGoals,
    req: &DoneGoalReq,
    ctx: &OpCtx<'_>,
) -> Result<Option<(String, String)>, HostError> {
    let idx = resolve_goal_index(&room.goals, req.goal.as_deref(), ctx.actor)?;
    if room.goals[idx].state != GoalState::Active {
        return Err(ended_goal_error(&room.goals, &room.goals[idx], ctx.actor));
    }
    if let Some(tree) = ctx.tree {
        tree.check_tend(ctx.actor, room.goals[idx].session.as_deref())?;
    }
    let summary = validate_non_empty(Some(&req.summary), GOAL_DETAIL_LIMIT, "summary")?;
    let goal = &mut room.goals[idx];
    if req.drop {
        goal.state = GoalState::Dropped;
    } else {
        let has_open = goal.items.iter().any(|i| i.state == GoalItemState::Open);
        if has_open && goal.session.is_some() {
            return Err(HostError::new(
                "invalid_input",
                "goal has open items; finish or drop them, or pass drop: true",
            ));
        }
        if goal.session.is_none() {
            for item in &mut goal.items {
                if item.state == GoalItemState::Open {
                    item.state = GoalItemState::Dropped;
                }
            }
        }
        goal.state = GoalState::Done;
    }
    goal.summary = summary;
    goal.updated_at_ms = ctx.now_ms;
    goal.ended_at_ms = Some(ctx.now_ms);
    Ok(goal.session.clone().map(|s| (s, goal.id.clone())))
}

pub(crate) fn apply_transfer_goal(
    room: &mut RoomGoals,
    goal_id: &str,
    to_session: &str,
    to_is_root: bool,
    now_ms: i64,
) -> TransferAction {
    let Some(goal_idx) = room
        .goals
        .iter()
        .position(|g| g.id == goal_id && g.state == GoalState::Active)
    else {
        return TransferAction::None;
    };
    if to_is_root {
        room.goals[goal_idx].session = None;
        room.goals[goal_idx].updated_at_ms = now_ms;
        return TransferAction::Release {
            session: to_session.to_owned(),
            goal_id: goal_id.to_owned(),
        };
    }
    let parent_idx = room.goals.iter().position(|g| {
        g.state == GoalState::Active
            && g.session.as_deref() == Some(to_session)
            && g.id != goal_id
    });
    let Some(p_idx) = parent_idx else {
        room.goals[goal_idx].session = Some(to_session.to_owned());
        room.goals[goal_idx].updated_at_ms = now_ms;
        return TransferAction::None;
    };
    fold_goal_into_parent(room, goal_idx, p_idx, to_session, now_ms)
}

fn fold_goal_into_parent(
    room: &mut RoomGoals,
    closing_idx: usize,
    parent_idx: usize,
    to_session: &str,
    now_ms: i64,
) -> TransferAction {
    let heading_text = truncate_chars(&room.goals[closing_idx].text, GOAL_ITEM_TEXT_LIMIT);
    let leaf_texts = open_leaf_texts(&room.goals[closing_idx].items);
    let parent_id = room.goals[parent_idx].id.clone();
    let closing_id = room.goals[closing_idx].id.clone();

    let parent = &mut room.goals[parent_idx];
    let heading_num = parent.items.iter().map(|i| i.number).max().unwrap_or(0) + 1;
    parent.items.push(GoalItem {
        number: heading_num,
        parent: 0,
        text: heading_text,
        state: GoalItemState::Open,
    });
    for (offset, leaf) in leaf_texts.into_iter().enumerate() {
        let number = heading_num + 1 + u32::try_from(offset).unwrap_or(u32::MAX);
        parent.items.push(GoalItem {
            number,
            parent: heading_num,
            text: truncate_chars(&leaf, GOAL_ITEM_TEXT_LIMIT),
            state: GoalItemState::Open,
        });
    }
    parent.updated_at_ms = now_ms;

    let closing = &mut room.goals[closing_idx];
    closing.state = GoalState::Dropped;
    closing.session = None;
    closing.folded_goal = parent_id.clone();
    closing.folded_item = heading_num;
    closing.summary = format!("folded into {parent_id} item #{heading_num}");
    closing.updated_at_ms = now_ms;
    closing.ended_at_ms = Some(now_ms);

    TransferAction::Folded {
        session: to_session.to_owned(),
        folded_goal_id: closing_id,
        parent_goal_id: parent_id,
    }
}

fn open_leaf_texts(items: &[GoalItem]) -> Vec<String> {
    let open_parents: BTreeSet<u32> = items
        .iter()
        .filter(|i| i.state == GoalItemState::Open && i.parent > 0)
        .map(|i| i.parent)
        .collect();
    items
        .iter()
        .filter(|i| i.state == GoalItemState::Open && !open_parents.contains(&i.number))
        .map(|i| i.text.clone())
        .collect()
}

pub(crate) fn recent_journal(entries: &[GoalJournalEntry]) -> JournalGoalRes {
    let older = entries.len().saturating_sub(GOAL_JOURNAL_LIMIT);
    let recent = entries
        .iter()
        .rev()
        .take(GOAL_JOURNAL_LIMIT)
        .cloned()
        .collect();
    JournalGoalRes {
        entries: recent,
        older,
    }
}

pub(crate) fn filter_and_sort_list(
    goals: &[GoalRecord],
    session_filter: Option<&str>,
    root_id: Option<&str>,
    all: bool,
) -> Vec<GoalRecord> {
    let filter = session_filter.map(str::trim).filter(|s| !s.is_empty());
    let mut out: Vec<GoalRecord> = goals
        .iter()
        .filter(|g| all || g.state == GoalState::Active)
        .filter(|g| match filter {
            None => true,
            Some(s) if root_id == Some(s) => g.session.is_none(),
            Some(s) => g.session.as_deref() == Some(s),
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        let a_rank = u8::from(a.state != GoalState::Active);
        let b_rank = u8::from(b.state != GoalState::Active);
        a_rank.cmp(&b_rank).then_with(|| b.number.cmp(&a.number))
    });
    out.truncate(GOAL_LIST_LIMIT);
    out
}
