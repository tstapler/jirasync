//! Single-purpose write/read operations (components, links, rank, sprints, attribution).
//! Write operations take `execute`: false renders what would happen and touches nothing.
//! Every executed write is read back and compared, because a 2xx does not prove a change.

use anyhow::{Result, bail};

use crate::domain::changelog::{ChangeEntry, recent};
use crate::domain::fields::is_valid_key;
use crate::domain::index::{rank_value, sprint_ids};
use crate::domain::links::LinkSpec;
use crate::ports::{Backend, Component, RankPos};

fn check_key(k: &str) -> Result<()> {
    if is_valid_key(k) { Ok(()) } else { bail!("invalid issue key {k:?}") }
}

fn dry(execute: bool) -> &'static str {
    if execute { "" } else { "[dry-run] " }
}

pub async fn components_create<B: Backend>(b: &B, project: &str, name: &str, description: Option<&str>, execute: bool) -> Result<Vec<String>> {
    if name.trim().is_empty() {
        bail!("component name is empty");
    }
    if b.list_components(project).await?.iter().any(|c: &Component| c.name == name) {
        return Ok(vec![format!("component '{name}' already exists in {project}; nothing to do")]);
    }
    if !execute {
        return Ok(vec![format!("{}would create component '{name}' in {project}", dry(false))]);
    }
    b.create_component(project, name, description).await?;
    if !b.list_components(project).await?.iter().any(|c| c.name == name) {
        bail!("created component '{name}' but it is not listed in {project} afterwards");
    }
    Ok(vec![format!("created component '{name}' in {project} (verified by listing)")])
}

fn describe(spec: &LinkSpec) -> String {
    format!("{} --out {} --in {}", spec.link_type, spec.out, spec.inn)
}

pub async fn link_create<B: Backend>(b: &B, spec: &LinkSpec, execute: bool) -> Result<Vec<String>> {
    check_key(&spec.out)?;
    check_key(&spec.inn)?;
    if spec.link_type.trim().is_empty() {
        bail!("link type is empty");
    }
    if !execute {
        return Ok(vec![format!("{}would create link {}", dry(false), describe(spec))]);
    }
    b.create_link(spec).await?;
    // The --in issue must now carry `Type:out:<out>`; a reversed direction shows up here.
    let want = spec.expected_on(&spec.inn).expect("inn is an endpoint");
    let have: Vec<String> = b.list_links(&spec.inn).await?.into_iter().map(|l| format!("{}:{}:{}", l.link_type, l.direction, l.other)).collect();
    if !have.contains(&want) {
        bail!("created link {} but {} does not show '{want}' afterwards (direction reversed or link missing); it has: {}", describe(spec), spec.inn, have.join(", "));
    }
    Ok(vec![format!("created link {} (verified on {})", describe(spec), spec.inn)])
}

pub async fn link_delete<B: Backend>(b: &B, spec: &LinkSpec, execute: bool) -> Result<Vec<String>> {
    check_key(&spec.out)?;
    check_key(&spec.inn)?;
    if !execute {
        return Ok(vec![format!("{}would delete link {}", dry(false), describe(spec))]);
    }
    b.delete_link(spec).await?;
    let want = spec.expected_on(&spec.inn).expect("inn is an endpoint");
    if b.list_links(&spec.inn).await?.iter().any(|l| format!("{}:{}:{}", l.link_type, l.direction, l.other) == want) {
        bail!("deleted link {} but {} still shows '{want}'", describe(spec), spec.inn);
    }
    Ok(vec![format!("deleted link {} (verified gone from {})", describe(spec), spec.inn)])
}

pub async fn rank<B: Backend>(b: &B, key: &str, pos: &RankPos, execute: bool) -> Result<Vec<String>> {
    let (other, word) = match pos {
        RankPos::Before(o) => (o, "before"),
        RankPos::After(o) => (o, "after"),
    };
    check_key(key)?;
    check_key(other)?;
    if !execute {
        return Ok(vec![format!("{}would rank {key} {word} {other}", dry(false))]);
    }
    b.rank(key, pos).await?;
    let (a, o) = (rank_value(&b.get_issue(key).await?["fields"]), rank_value(&b.get_issue(other).await?["fields"]));
    match (a, o) {
        (Some(a), Some(o)) => {
            let ok = if word == "before" { a < o } else { a > o };
            if !ok {
                bail!("ranked {key} {word} {other} but the rank values do not reflect it ({key}={a}, {other}={o})");
            }
            Ok(vec![format!("ranked {key} {word} {other} (verified: {a} vs {o})")])
        }
        _ => Ok(vec![format!("ranked {key} {word} {other} (no rank field in the issue payload; not verified)")]),
    }
}

pub async fn sprint_add<B: Backend>(b: &B, sprint: u64, keys: &[String], execute: bool) -> Result<Vec<String>> {
    if keys.is_empty() {
        bail!("no issue keys given");
    }
    keys.iter().try_for_each(|k| check_key(k))?;
    if !execute {
        return Ok(vec![format!("{}would add {} issue(s) to sprint {sprint}: {}", dry(false), keys.len(), keys.join(", "))]);
    }
    b.add_to_sprint(sprint, keys).await?;
    let mut missing = vec![];
    for k in keys {
        if !sprint_ids(&b.get_issue(k).await?["fields"]).contains(&sprint) {
            missing.push(k.clone());
        }
    }
    if !missing.is_empty() {
        bail!("added to sprint {sprint} but read-back does not show it on: {}", missing.join(", "));
    }
    Ok(vec![format!("added {} issue(s) to sprint {sprint} (verified)", keys.len())])
}

/// Newest `limit` changes per key.
pub async fn attribution<B: Backend>(b: &B, keys: &[String], limit: usize) -> Result<Vec<(String, Vec<ChangeEntry>)>> {
    keys.iter().try_for_each(|k| check_key(k))?;
    let mut out = vec![];
    for k in keys {
        out.push((k.clone(), recent(b.changelog(k).await?, limit)));
    }
    Ok(out)
}
