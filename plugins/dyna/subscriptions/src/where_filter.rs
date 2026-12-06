use crate::host::HostError;
use crate::models::EventFields;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhereKey {
    Repo,
    Number,
    Author,
    Actor,
    Label,
    Kind,
    Service,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhereOp {
    Eq,
    NotEq,
    Contains,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WhereClause {
    pub key: WhereKey,
    pub op: WhereOp,
    pub values: Vec<String>,
}

pub(crate) fn parse_clauses(raw: &[String]) -> Result<Vec<WhereClause>, HostError> {
    raw.iter().map(|item| parse_clause(item)).collect()
}

pub(crate) fn parse_clause(raw: &str) -> Result<WhereClause, HostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HostError::new("invalid_where", "where clause cannot be empty"));
    }
    let (key_str, op, val_str) = split_operator(trimmed)?;
    let key = parse_key(key_str)?;
    validate_key_op(key, op)?;
    let values = parse_values(key, op, val_str)?;
    Ok(WhereClause { key, op, values })
}

fn split_operator(clause: &str) -> Result<(&str, WhereOp, &str), HostError> {
    let candidates = [
        (clause.find("!="), WhereOp::NotEq, 2usize),
        (clause.find('='), WhereOp::Eq, 1usize),
        (clause.find('~'), WhereOp::Contains, 1usize),
    ];
    let best = candidates
        .into_iter()
        .filter_map(|(pos, op, len)| pos.map(|p| (p, op, len)))
        .min_by_key(|(pos, _, _)| *pos);
    let Some((pos, op, len)) = best else {
        return Err(HostError::new(
            "invalid_where",
            format!("where clause '{clause}' missing operator (=, !=, or ~)"),
        ));
    };
    let key = clause[..pos].trim();
    let val = clause[pos + len..].trim();
    if key.is_empty() || val.is_empty() {
        return Err(HostError::new(
            "invalid_where",
            format!("where clause '{clause}' must have non-empty key and value"),
        ));
    }
    Ok((key, op, val))
}

fn parse_key(raw: &str) -> Result<WhereKey, HostError> {
    match raw {
        "repo" => Ok(WhereKey::Repo),
        "number" => Ok(WhereKey::Number),
        "author" => Ok(WhereKey::Author),
        "actor" => Ok(WhereKey::Actor),
        "label" => Ok(WhereKey::Label),
        "kind" => Ok(WhereKey::Kind),
        "service" => Ok(WhereKey::Service),
        "text" => Ok(WhereKey::Text),
        other => Err(HostError::new(
            "invalid_where",
            format!("unsupported where key '{other}'"),
        )),
    }
}

fn validate_key_op(key: WhereKey, op: WhereOp) -> Result<(), HostError> {
    if key == WhereKey::Text && op != WhereOp::Contains {
        return Err(HostError::new(
            "invalid_where",
            "text where clause must use '~' operator",
        ));
    }
    if key != WhereKey::Text && op == WhereOp::Contains {
        return Err(HostError::new(
            "invalid_where",
            "'~' operator is only supported for 'text'",
        ));
    }
    Ok(())
}

fn parse_values(key: WhereKey, op: WhereOp, raw: &str) -> Result<Vec<String>, HostError> {
    if op == WhereOp::Contains {
        return Ok(vec![raw.to_owned()]);
    }
    let mut values = Vec::new();
    for part in raw.split(',') {
        let item = part.trim();
        if item.is_empty() {
            return Err(HostError::new(
                "invalid_where",
                format!("empty value in where clause list '{raw}'"),
            ));
        }
        if key == WhereKey::Number && item.parse::<u64>().is_err() {
            return Err(HostError::new(
                "invalid_where",
                format!("number where value '{item}' must be an unsigned integer"),
            ));
        }
        values.push(item.to_owned());
    }
    Ok(values)
}

pub(crate) fn matches_where(clauses: &[WhereClause], items: &[EventFields]) -> bool {
    if clauses.is_empty() {
        return true;
    }
    items
        .iter()
        .any(|item| clauses.iter().all(|clause| clause_matches_item(clause, item)))
}

fn clause_matches_item(clause: &WhereClause, item: &EventFields) -> bool {
    match clause.key {
        WhereKey::Repo => match_scalar_ci(&item.repo, clause.op, &clause.values),
        WhereKey::Author => match_scalar(&item.author, clause.op, &clause.values),
        WhereKey::Actor => match_scalar(&item.actor, clause.op, &clause.values),
        WhereKey::Kind => match_scalar(&item.kind, clause.op, &clause.values),
        WhereKey::Service => match_scalar(&item.service, clause.op, &clause.values),
        WhereKey::Number => match item.number {
            Some(n) => match_scalar(&n.to_string(), clause.op, &clause.values),
            None => false,
        },
        WhereKey::Label => match_labels(&item.labels, clause.op, &clause.values),
        WhereKey::Text => match_text(&item.text, &clause.values),
    }
}

fn match_scalar_ci(actual: &str, op: WhereOp, values: &[String]) -> bool {
    if actual.is_empty() {
        return false;
    }
    let hit = values.iter().any(|v| v.eq_ignore_ascii_case(actual));
    match op {
        WhereOp::Eq => hit,
        WhereOp::NotEq => !hit,
        WhereOp::Contains => false,
    }
}

fn match_scalar(actual: &str, op: WhereOp, values: &[String]) -> bool {
    if actual.is_empty() {
        return false;
    }
    let hit = values.iter().any(|v| v == actual);
    match op {
        WhereOp::Eq => hit,
        WhereOp::NotEq => !hit,
        WhereOp::Contains => false,
    }
}

fn match_labels(labels: &[String], op: WhereOp, values: &[String]) -> bool {
    if labels.is_empty() {
        return false;
    }
    let hit = labels
        .iter()
        .any(|lbl| !lbl.is_empty() && values.iter().any(|v| v == lbl));
    match op {
        WhereOp::Eq => hit,
        WhereOp::NotEq => !hit,
        WhereOp::Contains => false,
    }
}

fn match_text(actual: &str, values: &[String]) -> bool {
    if actual.is_empty() {
        return false;
    }
    let lower = actual.to_lowercase();
    values
        .first()
        .is_some_and(|needle| lower.contains(&needle.to_lowercase()))
}
