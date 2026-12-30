use std::collections::BTreeSet;

use diesel::{prelude::*, sql_types::Text};

use super::{FailureResponse, Result};

#[derive(QueryableByName)]
struct Item {
    #[diesel(sql_type = Text)]
    detail: String,
}

macro_rules! items {
    ($table:ident, $detail:literal, $joins:literal) => {
        pub(super) fn $table(
            ids: &BTreeSet<String>,
            tid: &str,
            db: &mut SqliteConnection,
        ) -> Result<Vec<String>> {
            let rows = diesel::sql_query(concat!(
                "WITH team_names AS (
                    SELECT t.id, coalesce(i.code || ' ', '') || t.name AS name
                    FROM teams t LEFT JOIN institutions i ON i.id = t.institution_id AND i.tournament_id = ?1
                    WHERE t.tournament_id = ?1
                ), locations AS (
                    SELECT d.id, r.name || ' · Debate ' || d.number AS name
                    FROM debates d JOIN rounds r ON r.id = d.round_id AND r.tournament_id = ?1
                    WHERE d.tournament_id = ?1
                ), ballot_names AS (
                    SELECT b.id, j.name || ' · ' || l.name || ' · v' || b.version AS name
                    FROM ballots b JOIN judges j ON j.id = b.judge_id AND j.tournament_id = ?1
                    JOIN locations l ON l.id = b.debate_id WHERE b.tournament_id = ?1
                )
                SELECT ", $detail, " AS detail FROM ", stringify!($table), " x ",
                $joins, " WHERE x.id IN (SELECT value FROM json_each(?2))
                ORDER BY detail COLLATE NOCASE, x.id"
            ))
            .bind::<Text, _>(tid)
            .bind::<Text, _>(serde_json::json!(ids).to_string())
            .load::<Item>(db)?;
            if rows.len() != ids.len() {
                return Err(FailureResponse::NotFound(()));
            }
            Ok(rows.into_iter().map(|row| row.detail).collect())
        }
    };
}

items!(ballots, "b.name", "JOIN ballot_names b ON b.id = x.id");
items!(
    speaker_scores_of_ballot,
    "s.name || ' · ' || coalesce(x.score, 'No score') || ' · ' || b.name",
    "JOIN speakers s ON s.id = x.speaker_id AND s.tournament_id = ?1 JOIN ballot_names b ON b.id = x.ballot_id"
);
items!(
    team_ranks_of_ballot,
    "t.name || ' · ' || x.points || ' pts · ' || b.name",
    "JOIN team_names t ON t.id = x.team_id JOIN ballot_names b ON b.id = x.ballot_id"
);
items!(
    agg_speaker_results_of_debate,
    "s.name || ' · ' || l.name || ' · ' || coalesce(x.score, 'No score')",
    "JOIN speakers s ON s.id = x.speaker_id AND s.tournament_id = ?1 JOIN locations l ON l.id = x.debate_id"
);
items!(
    agg_team_results_of_debate,
    "t.name || ' · ' || l.name || ' · ' || coalesce(x.points || ' pts', 'No points')",
    "JOIN team_names t ON t.id = x.team_id JOIN locations l ON l.id = x.debate_id"
);
items!(
    judges_of_debate,
    "j.name || ' · ' || CASE x.status WHEN 'C' THEN 'Chair' WHEN 'T' THEN 'Trainee' ELSE 'Panelist' END || ' · ' || l.name",
    "JOIN judges j ON j.id = x.judge_id AND j.tournament_id = ?1 JOIN locations l ON l.id = x.debate_id"
);
items!(
    teams_of_debate,
    "t.name || ' · ' || l.name",
    "JOIN team_names t ON t.id = x.team_id JOIN locations l ON l.id = x.debate_id"
);
items!(debates, "l.name", "JOIN locations l ON l.id = x.id");
items!(
    judge_availability,
    "j.name || ' · ' || r.name",
    "JOIN judges j ON j.id = x.judge_id AND j.tournament_id = ?1 JOIN rounds r ON r.id = x.round_id AND r.tournament_id = ?1"
);
items!(
    judge_stated_eligibility,
    "j.name || ' · ' || r.name",
    "JOIN judges j ON j.id = x.judge_id AND j.tournament_id = ?1 JOIN rounds r ON r.id = x.round_id AND r.tournament_id = ?1"
);
items!(
    judge_clashes_of_judge,
    "a.name || ' · ' || b.name",
    "JOIN judges a ON a.id = x.judge1_id AND a.tournament_id = ?1 JOIN judges b ON b.id = x.judge2_id AND b.tournament_id = ?1"
);
items!(
    team_clashes_of_judge,
    "t.name || ' · ' || j.name",
    "JOIN team_names t ON t.id = x.team_id JOIN judges j ON j.id = x.judge_id AND j.tournament_id = ?1"
);
items!(
    team_availability,
    "t.name || ' · ' || r.name",
    "JOIN team_names t ON t.id = x.team_id JOIN rounds r ON r.id = x.round_id AND r.tournament_id = ?1"
);
items!(
    team_metrics,
    "t.name || ' · ' || x.metric_kind",
    "JOIN team_names t ON t.id = x.team_id"
);
items!(
    team_standings,
    "t.name || ' · Rank ' || x.rank",
    "JOIN team_names t ON t.id = x.team_id"
);
items!(
    speakers_of_team,
    "s.name || ' · ' || t.name",
    "JOIN speakers s ON s.id = x.speaker_id AND s.tournament_id = ?1 JOIN team_names t ON t.id = x.team_id"
);
items!(
    team_break_eligibility,
    "t.name || ' · ' || c.name",
    "JOIN team_names t ON t.id = x.team_id JOIN break_categories c ON c.id = x.break_category_id AND c.tournament_id = ?1"
);
items!(
    speaker_category_memberships,
    "s.name || ' · ' || c.name",
    "JOIN speakers s ON s.id = x.speaker_id AND s.tournament_id = ?1 JOIN speaker_categories c ON c.id = x.category_id AND c.tournament_id = ?1"
);
items!(
    speaker_category_implications,
    "a.name || ' → ' || b.name",
    "JOIN speaker_categories a ON a.id = x.child_category_id AND a.tournament_id = ?1 JOIN speaker_categories b ON b.id = x.parent_category_id AND b.tournament_id = ?1"
);
items!(speaker_categories, "x.name", "");
items!(break_categories, "x.name", "");
items!(judge_room_constraints, "j.name || ' · ' || c.private_name",
    "JOIN judges j ON j.id = x.judge_id AND j.tournament_id = ?1 LEFT JOIN rooms_of_category m ON m.id = x.category_id
    JOIN room_categories c ON c.id = coalesce(m.category_id, x.category_id) AND c.tournament_id = ?1");
items!(speaker_room_constraints, "s.name || ' · ' || c.private_name",
    "JOIN speakers s ON s.id = x.speaker_id AND s.tournament_id = ?1 LEFT JOIN rooms_of_category m ON m.id = x.category_id
    JOIN room_categories c ON c.id = coalesce(m.category_id, x.category_id) AND c.tournament_id = ?1");
items!(
    speaker_metrics,
    "s.name || ' · ' || x.metric_kind",
    "JOIN speakers s ON s.id = x.speaker_id AND s.tournament_id = ?1"
);
items!(
    speaker_standings,
    "s.name || ' · Rank ' || x.rank",
    "JOIN speakers s ON s.id = x.speaker_id AND s.tournament_id = ?1"
);
items!(speakers, "x.name", "");
items!(
    rooms_of_category,
    "r.name || ' · ' || c.private_name",
    "JOIN rooms r ON r.id = x.room_id AND r.tournament_id = ?1 JOIN room_categories c ON c.id = x.category_id AND c.tournament_id = ?1"
);
items!(room_categories, "x.private_name", "");
items!(rooms, "x.name", "");
items!(feedback_questions, "x.question", "");
items!(teams, "t.name", "JOIN team_names t ON t.id = x.id");
items!(judges, "x.name || ' (#' || x.number || ')'", "");
