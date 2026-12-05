//! Memory in SQLite, with versions and undo for all three kinds (ports
//! `core/memory_manager.py` and `curator.record_version` / `undo`).
//!
//! * personal: the user's name, preferences, likes and dislikes.
//! * professional: coding style, commit habits, architecture rules.
//! * project: one per project (keyed by the project folder's path).
//!
//! Every write goes through [`write`], which records a version (before and
//! after) in the same transaction, so any change can be undone, by the user
//! or the model. Memory is sent with every request, so each text is capped
//! at [`MEMORY_MAX_CHARS`].

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::store::{self, Store};
use crate::{Error, Result};

/// About 5,000 tokens per text at most.
pub const MEMORY_MAX_CHARS: usize = 20_000;

pub const DEFAULT_PERSONAL: &str = "# Personal Memory\nThis file contains personal preferences, name, personality, likes, and dislikes.\n";
pub const DEFAULT_PROFESSIONAL: &str = "# Professional Memory\nThis file contains coding style, commit habits, and general architecture rules.\n";
pub const DEFAULT_PROJECT: &str =
    "# Project Memory\nThis file contains project-specific rules, architecture, and context.\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Personal,
    Professional,
    Project,
}

impl Scope {
    pub const ALL: [Scope; 3] = [Scope::Personal, Scope::Professional, Scope::Project];

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Personal => "personal",
            Scope::Professional => "professional",
            Scope::Project => "project",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "personal" => Some(Scope::Personal),
            "professional" => Some(Scope::Professional),
            "project" => Some(Scope::Project),
            _ => None,
        }
    }

    pub fn default_text(self) -> &'static str {
        match self {
            Scope::Personal => DEFAULT_PERSONAL,
            Scope::Professional => DEFAULT_PROFESSIONAL,
            Scope::Project => DEFAULT_PROJECT,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Scope::Personal => "Personal",
            Scope::Professional => "Professional",
            Scope::Project => "Project",
        }
    }
}

/// Who made a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    User,
    Model,
    Curator,
    Undo,
    Import,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::User => "user",
            Source::Model => "model",
            Source::Curator => "curator",
            Source::Undo => "undo",
            Source::Import => "import",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "model" => Source::Model,
            "curator" => Source::Curator,
            "undo" => Source::Undo,
            "import" => Source::Import,
            _ => Source::User,
        }
    }
}

/// Which memory text: personal and professional are global, project needs
/// the project's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target<'a> {
    pub scope: Scope,
    pub project: &'a str,
}

impl<'a> Target<'a> {
    pub fn personal() -> Self {
        Target {
            scope: Scope::Personal,
            project: "",
        }
    }

    pub fn professional() -> Self {
        Target {
            scope: Scope::Professional,
            project: "",
        }
    }

    pub fn project(key: &'a str) -> Self {
        Target {
            scope: Scope::Project,
            project: key,
        }
    }

    /// A target for a scope; project scope needs a project.
    pub fn of(scope: Scope, project: Option<&'a str>) -> Result<Self> {
        match scope {
            Scope::Personal => Ok(Self::personal()),
            Scope::Professional => Ok(Self::professional()),
            Scope::Project => match project.filter(|p| !p.is_empty()) {
                Some(p) => Ok(Self::project(p)),
                None => Err(Error::Invalid(
                    "No project here, so there is no project memory.".into(),
                )),
            },
        }
    }

    fn key(&self) -> (&'static str, &str) {
        let project = if self.scope == Scope::Project {
            self.project
        } else {
            ""
        };
        (self.scope.as_str(), project)
    }
}

/// What to say when a text is over the limit (nothing is saved).
pub fn check_size(content: &str, scope: Scope) -> Result<()> {
    let n = content.chars().count();
    if n > MEMORY_MAX_CHARS {
        return Err(Error::Invalid(format!(
            "{} memory would be {} characters; the limit is {}. Memory is sent with every request (about {} \
             tokens each time), so keep it to the facts that matter and move long texts into project files.",
            scope.label(),
            group(n),
            group(MEMORY_MAX_CHARS),
            group(n / 4)
        )));
    }
    Ok(())
}

fn group(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The stored text, or None when it was never written.
pub fn stored(store: &Store, t: &Target<'_>) -> Result<Option<String>> {
    let (scope, project) = t.key();
    Ok(store
        .conn()
        .query_row(
            "SELECT content FROM memory WHERE scope = ?1 AND project = ?2",
            params![scope, project],
            |r| r.get(0),
        )
        .optional()?)
}

/// The text, or the default heading when it was never written.
pub fn read(store: &Store, t: &Target<'_>) -> Result<String> {
    Ok(stored(store, t)?.unwrap_or_else(|| t.scope.default_text().to_string()))
}

/// Details of one write.
#[derive(Debug, Clone, Default)]
pub struct WriteInfo<'a> {
    pub summary: &'a str,
    pub session_id: Option<&'a str>,
    /// What the model call behind an automatic update cost.
    pub cost: Option<f64>,
}

/// Replace a memory text and record the change, in one transaction. Returns
/// the new version's id, or None when the text didn't change. The size is
/// checked unless `check` is false (undo puts back what was there before).
pub fn write(
    store: &mut Store,
    t: &Target<'_>,
    content: &str,
    source: Source,
    info: &WriteInfo<'_>,
    check: bool,
) -> Result<Option<i64>> {
    if check {
        check_size(content, t.scope)?;
    }
    let before = read(store, t)?;
    if before == content {
        return Ok(None);
    }
    let (scope, project) = t.key();
    let now = store::now();
    let tx = store.conn_mut().transaction()?;
    tx.execute(
        "INSERT INTO memory (scope, project, content, updated) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (scope, project) DO UPDATE SET content = excluded.content, updated = excluded.updated",
        params![scope, project, content, now as i64],
    )?;
    tx.execute(
        "INSERT INTO memory_versions (scope, project, ts, source, session_id, summary, before, after, cost)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![scope, project, now, source.as_str(), info.session_id, info.summary, before, content, info.cost],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Some(id))
}

/// Add a note at the end (the model's `update_memory` tool).
pub fn append(
    store: &mut Store,
    t: &Target<'_>,
    note: &str,
    source: Source,
    info: &WriteInfo<'_>,
) -> Result<Option<i64>> {
    let before = read(store, t)?;
    let after = format!("{before}\n{}\n", note.trim_end());
    write(store, t, &after, source, info, true)
}

/// The memory sent to the model: personal, professional, then the active
/// project's under `## Active Project: <name>`. `project` is (key, name).
pub fn context(store: &Store, project: Option<(&str, &str)>) -> Result<String> {
    let mut out = format!(
        "{}\n\n{}\n\n",
        read(store, &Target::personal())?,
        read(store, &Target::professional())?
    );
    if let Some((key, name)) = project.filter(|(k, _)| !k.is_empty()) {
        out.push_str(&format!(
            "## Active Project: {name}\n{}\n",
            read(store, &Target::project(key))?
        ));
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub id: i64,
    pub scope: Scope,
    pub project: String,
    pub ts: f64,
    pub source: Source,
    pub session_id: Option<String>,
    pub summary: String,
    pub before: String,
    pub after: String,
    pub cost: Option<f64>,
}

fn version_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<Version> {
    Ok(Version {
        id: r.get(0)?,
        scope: Scope::parse(&r.get::<_, String>(1)?).unwrap_or(Scope::Project),
        project: r.get(2)?,
        ts: r.get(3)?,
        source: Source::parse(&r.get::<_, String>(4)?),
        session_id: r.get(5)?,
        summary: r.get(6)?,
        before: r.get(7)?,
        after: r.get(8)?,
        cost: r.get(9)?,
    })
}

const VERSION_COLUMNS: &str =
    "id, scope, project, ts, source, session_id, summary, before, after, cost";

pub fn version(store: &Store, id: i64) -> Result<Option<Version>> {
    Ok(store
        .conn()
        .query_row(
            &format!("SELECT {VERSION_COLUMNS} FROM memory_versions WHERE id = ?1"),
            [id],
            version_from,
        )
        .optional()?)
}

/// Changes to the global memory and (when given) one project's, newest first.
pub fn versions(store: &Store, project: Option<&str>, limit: usize) -> Result<Vec<Version>> {
    let mut stmt = store.conn().prepare(&format!(
        "SELECT {VERSION_COLUMNS} FROM memory_versions
         WHERE scope != 'project' OR (?1 IS NOT NULL AND project = ?1)
         ORDER BY id DESC LIMIT ?2"
    ))?;
    let rows = stmt.query_map(
        params![project.filter(|p| !p.is_empty()), limit as i64],
        version_from,
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Put back the text from before a change; recorded as an "undo" version.
/// Returns the new version (None when the text was already that).
pub fn undo(store: &mut Store, version_id: i64) -> Result<(Version, Option<i64>)> {
    let v = version(store, version_id)?
        .ok_or_else(|| Error::Invalid(format!("There is no memory change #{version_id}.")))?;
    let t = Target {
        scope: v.scope,
        project: &v.project,
    };
    let id = write(
        store,
        &t,
        &v.before,
        Source::Undo,
        &WriteInfo {
            summary: &format!("Undid change #{version_id}"),
            ..Default::default()
        },
        false,
    )?;
    Ok((v, id))
}

/// Undo the newest change to the global memory or this project's.
pub fn undo_last(store: &mut Store, project: Option<&str>) -> Result<(Version, Option<i64>)> {
    let last = versions(store, project, 1)?
        .into_iter()
        .next()
        .ok_or_else(|| Error::Invalid("There are no memory changes to undo.".into()))?;
    undo(store, last.id)
}

// --------------------------------------------------------- export / import

const MARK: &str = "<!-- omx memory:";

/// All memory as one Markdown text: each part starts with
/// `<!-- omx memory: <scope> [<project>] -->`.
pub fn export(store: &Store) -> Result<String> {
    let mut stmt = store.conn().prepare(
        "SELECT scope, project, content FROM memory
         ORDER BY CASE scope WHEN 'personal' THEN 0 WHEN 'professional' THEN 1 ELSE 2 END, project",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = String::new();
    for row in rows {
        let (scope, project, content) = row?;
        if project.is_empty() {
            out.push_str(&format!("{MARK} {scope} -->\n"));
        } else {
            out.push_str(&format!("{MARK} {scope} {project} -->\n"));
        }
        out.push_str(&content);
        if !content.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

/// Parts of an exported text: (scope, project, content).
pub fn parse_export(text: &str) -> Result<Vec<(Scope, String, String)>> {
    let mut parts: Vec<(Scope, String, String)> = Vec::new();
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end();
        if let Some(rest) = trimmed
            .strip_prefix(MARK)
            .and_then(|r| r.strip_suffix("-->"))
        {
            let rest = rest.trim();
            let (scope, project) = rest.split_once(' ').unwrap_or((rest, ""));
            let scope = Scope::parse(scope).ok_or_else(|| {
                Error::Invalid(format!("Unknown memory kind in the import: {scope}"))
            })?;
            if scope == Scope::Project && project.trim().is_empty() {
                return Err(Error::Invalid(
                    "A project part of the import names no project.".into(),
                ));
            }
            parts.push((scope, project.trim().to_string(), String::new()));
        } else if let Some(last) = parts.last_mut() {
            last.2.push_str(line);
        } else if !trimmed.is_empty() {
            return Err(Error::Invalid(format!(
                "Not an omx memory export: it should start with a line like `{MARK} personal -->`."
            )));
        }
    }
    Ok(parts)
}

/// Write every part of an exported text (each recorded as an "import"
/// version). Sizes are checked before anything is written. Returns how many
/// texts changed.
pub fn import(store: &mut Store, text: &str) -> Result<usize> {
    let parts = parse_export(text)?;
    for (scope, _, content) in &parts {
        check_size(content, *scope)?;
    }
    let mut changed = 0;
    for (scope, project, content) in &parts {
        let t = Target {
            scope: *scope,
            project,
        };
        let info = WriteInfo {
            summary: "Imported",
            ..Default::default()
        };
        if write(store, &t, content, Source::Import, &info, true)?.is_some() {
            changed += 1;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "/home/me/code/alpha";

    fn store() -> Store {
        Store::open_in_memory().unwrap()
    }

    #[test]
    fn defaults_and_context() {
        let s = store();
        assert_eq!(read(&s, &Target::personal()).unwrap(), DEFAULT_PERSONAL);
        assert!(stored(&s, &Target::project(P)).unwrap().is_none());
        let ctx = context(&s, Some((P, "alpha"))).unwrap();
        assert_eq!(
            ctx,
            format!(
                "{DEFAULT_PERSONAL}\n\n{DEFAULT_PROFESSIONAL}\n\n## Active Project: alpha\n{DEFAULT_PROJECT}\n"
            )
        );
        assert!(!context(&s, None).unwrap().contains("Active Project"));
    }

    #[test]
    fn every_write_is_a_version_and_undo_works_for_all_kinds() {
        let mut s = store();
        for t in [
            Target::personal(),
            Target::professional(),
            Target::project(P),
        ] {
            let first = write(&mut s, &t, "one", Source::User, &WriteInfo::default(), true)
                .unwrap()
                .unwrap();
            let second = append(&mut s, &t, "two", Source::Model, &WriteInfo::default())
                .unwrap()
                .unwrap();
            assert_eq!(read(&s, &t).unwrap(), "one\ntwo\n");
            let (undone, id) = undo(&mut s, second).unwrap();
            assert_eq!(undone.source, Source::Model);
            assert_eq!(read(&s, &t).unwrap(), "one");
            let back = version(&s, id.unwrap()).unwrap().unwrap();
            assert_eq!(
                (back.source, back.summary.as_str()),
                (Source::Undo, format!("Undid change #{second}").as_str())
            );
            // undoing the undo brings the change back
            undo(&mut s, id.unwrap()).unwrap();
            assert_eq!(read(&s, &t).unwrap(), "one\ntwo\n");
            assert!(first < second);
        }
        // other projects' memory is separate
        assert_eq!(
            read(&s, &Target::project("/other")).unwrap(),
            DEFAULT_PROJECT
        );
    }

    #[test]
    fn unchanged_text_records_nothing() {
        let mut s = store();
        let t = Target::personal();
        assert!(
            write(
                &mut s,
                &t,
                DEFAULT_PERSONAL,
                Source::User,
                &WriteInfo::default(),
                true
            )
            .unwrap()
            .is_none()
        );
        write(&mut s, &t, "x", Source::User, &WriteInfo::default(), true).unwrap();
        assert!(
            write(&mut s, &t, "x", Source::User, &WriteInfo::default(), true)
                .unwrap()
                .is_none()
        );
        assert_eq!(versions(&s, None, 10).unwrap().len(), 1);
    }

    #[test]
    fn size_limit() {
        let mut s = store();
        let t = Target::project(P);
        let big = "x".repeat(MEMORY_MAX_CHARS + 1);
        let err = write(&mut s, &t, &big, Source::User, &WriteInfo::default(), true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("20,001 characters") && err.contains("limit is 20,000"),
            "{err}"
        );
        assert!(stored(&s, &t).unwrap().is_none());
        // appends are checked against the whole text
        write(
            &mut s,
            &t,
            &"y".repeat(MEMORY_MAX_CHARS - 5),
            Source::User,
            &WriteInfo::default(),
            true,
        )
        .unwrap();
        assert!(
            append(
                &mut s,
                &t,
                "a longer note",
                Source::Model,
                &WriteInfo::default()
            )
            .is_err()
        );
    }

    #[test]
    fn versions_and_undo_last_are_per_project() {
        let mut s = store();
        write(
            &mut s,
            &Target::project("/a"),
            "a1",
            Source::User,
            &WriteInfo::default(),
            true,
        )
        .unwrap();
        write(
            &mut s,
            &Target::personal(),
            "me",
            Source::User,
            &WriteInfo::default(),
            true,
        )
        .unwrap();
        let info = WriteInfo {
            summary: "curated",
            session_id: Some("sess"),
            cost: Some(0.002),
        };
        write(
            &mut s,
            &Target::project("/b"),
            "b1",
            Source::Curator,
            &info,
            true,
        )
        .unwrap();
        let in_a = versions(&s, Some("/a"), 10).unwrap();
        assert_eq!(
            in_a.iter().map(|v| v.after.as_str()).collect::<Vec<_>>(),
            ["me", "a1"]
        );
        let b = &versions(&s, Some("/b"), 10).unwrap()[0];
        assert_eq!(
            (b.session_id.as_deref(), b.cost, b.summary.as_str()),
            (Some("sess"), Some(0.002), "curated")
        );
        // newest change seen from project /a is the personal one
        let (v, _) = undo_last(&mut s, Some("/a")).unwrap();
        assert_eq!(v.scope, Scope::Personal);
        assert_eq!(read(&s, &Target::personal()).unwrap(), DEFAULT_PERSONAL);
        assert_eq!(read(&s, &Target::project("/b")).unwrap(), "b1");
        assert!(undo(&mut s, 999).is_err());
        assert!(undo_last(&mut store(), None).is_err());
    }

    #[test]
    fn export_and_import_roundtrip() {
        let mut s = store();
        write(
            &mut s,
            &Target::personal(),
            "# Me\nlikes tea",
            Source::User,
            &WriteInfo::default(),
            true,
        )
        .unwrap();
        write(
            &mut s,
            &Target::professional(),
            "tabs\n",
            Source::User,
            &WriteInfo::default(),
            true,
        )
        .unwrap();
        write(
            &mut s,
            &Target::project(P),
            "uses rust\n",
            Source::User,
            &WriteInfo::default(),
            true,
        )
        .unwrap();
        let text = export(&s).unwrap();
        assert!(text.starts_with("<!-- omx memory: personal -->\n# Me\nlikes tea\n"));
        assert!(text.contains(&format!("<!-- omx memory: project {P} -->\nuses rust\n")));

        let mut other = store();
        assert_eq!(import(&mut other, &text).unwrap(), 3);
        assert_eq!(read(&other, &Target::project(P)).unwrap(), "uses rust\n");
        assert_eq!(
            read(&other, &Target::personal()).unwrap(),
            "# Me\nlikes tea\n"
        );
        assert!(
            versions(&other, Some(P), 10)
                .unwrap()
                .iter()
                .all(|v| v.source == Source::Import)
        );
        assert_eq!(import(&mut other, &text).unwrap(), 0);
        assert!(import(&mut other, "just some text").is_err());
        assert!(import(&mut other, "<!-- omx memory: project -->\nx").is_err());
    }
}
