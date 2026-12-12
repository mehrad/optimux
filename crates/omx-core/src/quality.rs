//! Local human feedback for completed OMX tasks.

use std::hash::{DefaultHasher, Hash, Hasher};

use rusqlite::params;
use serde::Serialize;

use crate::Result;
use crate::store::{Store, now};

/// A stable, local classification. The prompt itself is never persisted here.
pub fn use_case(message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    let contains = |terms: &[&str]| terms.iter().any(|term| text.contains(term));
    if contains(&["debug", "fix ", "bug", "fails", "failing", "error"]) {
        "debugging"
    } else if contains(&["refactor", "rename", "reorganize"]) {
        "refactoring"
    } else if contains(&["docs", "readme", "documentation"]) {
        "documentation"
    } else if contains(&["review", "audit"]) {
        "review"
    } else if contains(&["test", "coverage"]) {
        "tests"
    } else if contains(&["implement", "add ", "feature", "build "]) {
        "feature"
    } else if contains(&["explain", "describe", "why ", "how "]) {
        "explanation"
    } else {
        "other"
    }
}

/// Invite feedback for difficult completions and sample routine answers.
pub fn offer(store: &Store, id: &str) -> Result<bool> {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    let sample = hasher.finish().is_multiple_of(10);
    let time = now();
    let changed = store.conn().execute(
        "INSERT OR IGNORE INTO task_feedback (task_id, trigger, offered_at, updated_at)
         SELECT id, CASE WHEN escalated = 1 THEN 'escalated' WHEN outcome <> 'ok' THEN outcome
                         ELSE 'sample' END, ?2, ?2
         FROM tasks WHERE id = ?1 AND model <> '' AND
            (escalated = 1 OR outcome IN ('step_limit', 'stuck') OR (?3 AND outcome = 'ok'))",
        params![id, time, sample],
    )?;
    Ok(changed == 1)
}

pub enum Rating {
    Up,
    Down,
    Skip,
    Clear,
}

pub fn rate(store: &Store, id: &str, rating: Rating, reason: Option<&str>) -> Result<()> {
    let (vote, skipped, reason) = match rating {
        Rating::Up => (Some(1), false, None),
        Rating::Down => (Some(-1), false, reason),
        Rating::Skip => (None, true, None),
        Rating::Clear => (None, false, None),
    };
    let changed = store.conn().execute(
        "INSERT INTO task_feedback (task_id, vote, skipped, reason, updated_at)
         SELECT id, ?2, ?3, ?4, ?5 FROM tasks WHERE id = ?1
             AND model <> '' AND outcome IN ('ok', 'step_limit', 'stuck')
         ON CONFLICT(task_id) DO UPDATE SET vote = excluded.vote, skipped = excluded.skipped,
             reason = excluded.reason, updated_at = excluded.updated_at",
        params![id, vote, skipped, reason, now()],
    )?;
    if changed == 0 {
        return Err(crate::Error::Invalid(
            "No completed answer to rate for that task.".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub model: String,
    pub use_case: String,
    pub role: String,
    pub tasks: u64,
    pub finished: u64,
    pub escalated: u64,
    pub invited: u64,
    pub positive: u64,
    pub negative: u64,
    pub skipped: u64,
    pub sample_positive: u64,
    pub sample_negative: u64,
    pub fully_priced: u64,
    pub cost_per_finished: Option<f64>,
    pub avg_latency_ms: Option<f64>,
}

pub fn summarize(store: &Store, project: Option<&str>, since: f64) -> Result<Vec<Summary>> {
    let mut stmt = store.conn().prepare(
        "SELECT t.model, t.use_case, t.agent_role, COUNT(*),
            SUM(t.outcome = 'ok'), SUM(t.escalated),
            SUM(f.offered_at IS NOT NULL),
            SUM(f.vote IS 1), SUM(f.vote IS -1), SUM(f.skipped IS 1),
            SUM(CASE WHEN f.trigger = 'sample' AND f.vote = 1 THEN 1 ELSE 0 END),
            SUM(CASE WHEN f.trigger = 'sample' AND f.vote = -1 THEN 1 ELSE 0 END),
            SUM(t.cost IS NOT NULL AND t.calls_without_cost = 0),
            SUM(CASE WHEN t.calls_without_cost = 0 THEN t.cost END) /
                NULLIF(SUM(t.outcome = 'ok' AND t.cost IS NOT NULL AND t.calls_without_cost = 0), 0),
            AVG(t.duration_ms)
         FROM tasks t LEFT JOIN task_feedback f ON f.task_id = t.id
         WHERE t.ts >= ?1 AND (?2 IS NULL OR t.project = ?2) AND t.model <> '' AND t.outcome IS NOT NULL
         GROUP BY t.model, t.use_case, t.agent_role
         ORDER BY t.use_case, t.model, t.agent_role",
    )?;
    let rows = stmt.query_map(params![since, project], |row| {
        Ok(Summary {
            model: row.get(0)?,
            use_case: row.get(1)?,
            role: row.get(2)?,
            tasks: row.get::<_, i64>(3)? as u64,
            finished: row.get::<_, i64>(4)? as u64,
            escalated: row.get::<_, i64>(5)? as u64,
            invited: row.get::<_, i64>(6)? as u64,
            positive: row.get::<_, i64>(7)? as u64,
            negative: row.get::<_, i64>(8)? as u64,
            skipped: row.get::<_, i64>(9)? as u64,
            sample_positive: row.get::<_, i64>(10)? as u64,
            sample_negative: row.get::<_, i64>(11)? as u64,
            fully_priced: row.get::<_, i64>(12)? as u64,
            cost_per_finished: row.get(13)?,
            avg_latency_ms: row.get(14)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_uses_one_vote_per_task_and_skips_are_unrated() {
        let store = Store::open_in_memory().unwrap();
        for n in 0..6 {
            let id = n.to_string();
            store
                .conn()
                .execute(
                    "INSERT INTO tasks (id, ts, project, model, outcome, cost, use_case)
                 VALUES (?1, 1, 'alpha', 'm', 'ok', 0.01, 'tests')",
                    [&id],
                )
                .unwrap();
            for _ in 0..2 {
                store
                    .conn()
                    .execute("INSERT INTO usage (task_id, ts) VALUES (?1, 1)", [&id])
                    .unwrap();
            }
            rate(&store, &id, Rating::Up, None).unwrap();
            if n == 3 {
                rate(&store, &id, Rating::Down, Some("incorrect")).unwrap();
            } else if n > 3 {
                rate(&store, &id, Rating::Skip, None).unwrap();
            }
        }
        let rows = summarize(&store, Some("alpha"), 0.0).unwrap();
        let r = &rows[0];
        assert_eq!((r.tasks, r.positive, r.negative, r.skipped), (6, 3, 1, 2));
        assert!((r.cost_per_finished.unwrap() - 0.01).abs() < 1e-9);
        assert!(summarize(&store, Some("beta"), 0.0).unwrap().is_empty());
        assert!(summarize(&store, None, 2.0).unwrap().is_empty());
    }
    #[test]
    fn recommendations_require_comparable_samples_and_known_nonincreasing_prices() {
        let store = Store::open_in_memory().unwrap();
        let mut config = crate::config::Config::default();
        config.routing.simple = "ollama/small".into();
        config.routing.complex = "ollama/large".into();
        for (model, vote) in [("ollama/large", -1), ("ollama/small", 1)] {
            for n in 0..25 {
                let id = format!("{model}-{n}");
                store.conn().execute(
                    "INSERT INTO tasks (id, ts, project, model, outcome, use_case, agent_role, conductor_tier)
                     VALUES (?1, 1, 'alpha', ?2, 'ok', 'tests', 'executor', 'complex')",
                    params![id, model],
                ).unwrap();
                store
                    .conn()
                    .execute(
                        "INSERT INTO task_feedback (task_id, trigger, vote, updated_at)
                     VALUES (?1, 'sample', ?2, 1)",
                        params![id, vote],
                    )
                    .unwrap();
            }
        }
        let advice = recommendations(&store, &config, "alpha", 10.0).unwrap();
        assert_eq!(advice.len(), 1);
        assert_eq!(advice[0].candidate, "ollama/small");
        assert_eq!(advice[0].candidate_total, 25);
        assert!(
            recommendations(&store, &config, "beta", 10.0)
                .unwrap()
                .is_empty()
        );
        assert!(
            recommendations(&store, &config, "alpha", 100.0 * 86_400.0)
                .unwrap()
                .is_empty()
        );

        config.models.insert(
            "ollama/small".into(),
            crate::config::ModelConfig {
                input_cost_per_mtok: Some(1.0),
                output_cost_per_mtok: Some(1.0),
                ..Default::default()
            },
        );
        assert!(
            recommendations(&store, &config, "alpha", 10.0)
                .unwrap()
                .is_empty()
        );
    }
}

/// Conservative comparison of comparable, randomly invited tasks.
pub const ADAPTIVE_RULE: &str = "sampled-wilson-95-v1";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recommendation {
    pub tier: crate::router::Tier,
    pub use_case: String,
    pub original: String,
    pub candidate: String,
    pub original_positive: u64,
    pub original_total: u64,
    pub candidate_positive: u64,
    pub candidate_total: u64,
}

pub fn recommendations(
    store: &Store,
    config: &crate::config::Config,
    project: &str,
    now: f64,
) -> Result<Vec<Recommendation>> {
    use std::collections::BTreeMap;

    use crate::pricing::prices_for;
    use crate::router::Tier;
    use crate::tiers::model_of;

    let simple = &config.routing.simple;
    let complex = &config.routing.complex;
    if simple == complex {
        return Ok(Vec::new());
    }
    let mut stmt = store.conn().prepare(
        "SELECT t.conductor_tier, t.use_case, t.model, SUM(f.vote = 1), COUNT(*)
         FROM tasks t JOIN task_feedback f ON f.task_id = t.id
         WHERE t.project = ?1 AND t.ts >= ?2 AND t.ts <= ?3
           AND t.model IN (?4, ?5) AND t.escalated = 0 AND t.outcome = 'ok'
           AND t.agent_role = 'executor' AND t.conductor_tier IN ('simple', 'complex')
           AND t.use_case NOT IN ('other', 'unknown') AND f.trigger = 'sample' AND f.vote IS NOT NULL
         GROUP BY t.conductor_tier, t.use_case, t.model HAVING COUNT(*) >= 20",
    )?;
    let cohorts = stmt
        .query_map(
            params![project, now - 90.0 * 86_400.0, now, simple, complex],
            |row| {
                Ok((
                    (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                    (
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)? as u64,
                        row.get::<_, i64>(4)? as u64,
                    ),
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut grouped = BTreeMap::<_, Vec<_>>::new();
    for (cohort, model) in cohorts {
        grouped.entry(cohort).or_default().push(model);
    }
    let mut advice = Vec::new();
    for ((tier, use_case), pair) in grouped {
        let Some(tier) = Tier::parse(&tier) else {
            continue;
        };
        let original = model_of(&config.routing, tier);
        let candidate = model_of(&config.routing, tier.other());
        let [a, b] = pair.as_slice() else { continue };
        let (baseline, challenger) = if a.0 == original { (a, b) } else { (b, a) };
        let (Some(old_prices), Some(new_prices)) = (
            prices_for(config, original).1,
            prices_for(config, candidate).1,
        ) else {
            continue;
        };
        if new_prices.input > old_prices.input
            || new_prices.output > old_prices.output
            || new_prices.cached_input > old_prices.cached_input
            || new_prices.cache_write > old_prices.cache_write
        {
            continue;
        }
        let (_, old_upper) = wilson(baseline.1, baseline.2);
        let (new_lower, _) = wilson(challenger.1, challenger.2);
        if new_lower > old_upper {
            advice.push(Recommendation {
                tier,
                use_case,
                original: original.into(),
                candidate: candidate.into(),
                original_positive: baseline.1,
                original_total: baseline.2,
                candidate_positive: challenger.1,
                candidate_total: challenger.2,
            });
        }
    }
    Ok(advice)
}

fn wilson(positive: u64, total: u64) -> (f64, f64) {
    let n = total as f64;
    let p = positive as f64 / n;
    let z = 1.96_f64;
    let denominator = 1.0 + z.powi(2) / n;
    let centre = (p + z.powi(2) / (2.0 * n)) / denominator;
    let margin = z * ((p * (1.0 - p) + z.powi(2) / (4.0 * n)) / n).sqrt() / denominator;
    (centre - margin, centre + margin)
}
