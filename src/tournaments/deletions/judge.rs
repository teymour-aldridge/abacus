use axum::{Extension, Form, extract::Path, response::Redirect};
use diesel::prelude::*;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::Sender;

use super::{Delete, DeletionSet, Result, Review, Surface};
use crate::{
    auth::User,
    msg::{Msg, MsgContents},
    schema::{
        ballots, debates, feedback_of_judges, feedback_of_teams, judges,
        judges_of_debate as panel, rounds,
    },
    state::Conn,
    tournaments::{Tournament, participants::Judge},
    util_resp::{StandardResponse, see_other_ok},
};

#[derive(Deserialize)]
pub(crate) struct DeleteJudge {
    snapshot_version: Option<String>,
}

struct Removal {
    plan: DeletionSet,
    debates: Vec<String>,
    rounds: std::collections::BTreeSet<String>,
}

impl Delete for Judge {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        use crate::schema::{
            judge_availability as av, judge_clashes_of_judge as clashes,
            judge_room_constraints as prefs, judge_stated_eligibility as el,
            team_clashes_of_judge as teams,
        };
        use crate::tournaments::{
            participants::DebateJudge, rooms::JudgeRoomConstraint,
        };
        let mut plan = DeletionSet::default();
        plan.judges.insert(self.id.clone());
        for assignment in panel::table
            .filter(panel::judge_id.eq(&self.id))
            .order(panel::id)
            .load::<DebateJudge>(db)?
        {
            if assignment.tournament_id != self.tournament_id {
                return Err(crate::util_resp::FailureResponse::NotFound(()));
            }
            plan.merge(assignment.collect_deletions(db)?);
        }
        for pref in prefs::table
            .filter(prefs::judge_id.eq(&self.id))
            .load::<JudgeRoomConstraint>(db)?
        {
            if pref.tournament_id != self.tournament_id {
                return Err(crate::util_resp::FailureResponse::NotFound(()));
            }
            plan.merge(pref.collect_deletions(db)?);
        }
        for (id, tid, round, _, available, comment) in av::table
            .filter(av::judge_id.eq(&self.id))
            .load::<(String, String, String, String, bool, Option<String>)>(
                db,
            )?
        {
            if tid != self.tournament_id {
                return Err(crate::util_resp::FailureResponse::NotFound(()));
            }
            plan.inputs.insert(
                format!("judge-availability:{id}"),
                json!([round, available, comment]),
            );
            plan.judge_availability.insert(id);
        }
        for (id, tid, round, _, available) in el::table
            .filter(el::judge_id.eq(&self.id))
            .load::<(String, String, String, String, bool)>(db)?
        {
            if tid != self.tournament_id {
                return Err(crate::util_resp::FailureResponse::NotFound(()));
            }
            plan.inputs.insert(
                format!("judge-eligibility:{id}"),
                json!([round, available]),
            );
            plan.judge_stated_eligibility.insert(id);
        }
        for (id, tid, first, second) in clashes::table
            .filter(
                clashes::judge1_id
                    .eq(&self.id)
                    .or(clashes::judge2_id.eq(&self.id)),
            )
            .load::<(String, String, String, String)>(db)?
        {
            if tid != self.tournament_id {
                return Err(crate::util_resp::FailureResponse::NotFound(()));
            }
            plan.inputs
                .insert(format!("judge-clash:{id}"), json!([first, second]));
            plan.judge_clashes_of_judge.insert(id);
        }
        for (id, tid, _, team) in teams::table
            .filter(teams::judge_id.eq(&self.id))
            .load::<(String, String, String, String)>(db)?
        {
            if tid != self.tournament_id {
                return Err(crate::util_resp::FailureResponse::NotFound(()));
            }
            plan.inputs.insert(format!("team-clash:{id}"), json!(team));
            plan.team_clashes_of_judge.insert(id);
        }
        Ok(plan)
    }
}

fn plan_removal(
    t: &Tournament,
    judge: &Judge,
    db: &mut SqliteConnection,
) -> Result<Removal> {
    let id = &judge.id;
    let assignments = panel::table
        .inner_join(debates::table.inner_join(rounds::table))
        .filter(panel::judge_id.eq(id))
        .filter(panel::tournament_id.eq(&t.id))
        .filter(debates::tournament_id.eq(&t.id))
        .filter(rounds::tournament_id.eq(&t.id))
        .order((rounds::seq, panel::id))
        .select((
            panel::id,
            panel::debate_id,
            panel::status,
            debates::number,
            rounds::id,
            rounds::name,
            rounds::completed,
            rounds::results_published_at.is_not_null(),
        ))
        .load::<(String, String, String, i64, String, String, bool, bool)>(
            db,
        )?;
    let mut affected = Vec::new();
    let mut round_ids = std::collections::BTreeSet::new();
    let mut blockers = Vec::new();
    let mut plan = judge.collect_deletions(db)?;
    for (_, debate, role, number, rid, name, completed, published) in
        &assignments
    {
        let label = format!("{name} · Debate {number}");
        if *completed || *published {
            blockers.push(format!(
                "{label}: retain this judge to preserve the completed results."
            ));
            continue;
        }
        if role == "C"
            || (role == "P"
                && panel::table
                    .filter(panel::debate_id.eq(debate))
                    .filter(panel::status.eq("C"))
                    .count()
                    .get_result::<i64>(db)?
                    == 0)
        {
            blockers.push(format!("{label}: assign another chair in the draw before deleting this judge."));
            continue;
        }

        affected.push(debate.clone());
        round_ids.insert(rid.clone());
    }
    plan.blocked.extend(blockers);
    let retained = ballots::table
        .filter(ballots::judge_id.eq(id))
        .select(ballots::id)
        .load::<String>(db)?;
    if retained.iter().any(|b| !plan.ballots.contains(b)) {
        plan.blocked.push("Ballots outside the removable assignments still reference this judge.".into());
    }
    let mut targets =
        assignments.iter().map(|a| a.0.as_str()).collect::<Vec<_>>();
    targets.push(id);
    if feedback_of_judges::table
        .filter(feedback_of_judges::tournament_id.eq(&t.id))
        .filter(
            feedback_of_judges::judge_id
                .eq(id)
                .or(feedback_of_judges::target_judge_id.eq_any(&targets)),
        )
        .count()
        .get_result::<i64>(db)?
        > 0
        || feedback_of_teams::table
            .filter(feedback_of_teams::tournament_id.eq(&t.id))
            .filter(feedback_of_teams::target_judge_id.eq_any(&targets))
            .count()
            .get_result::<i64>(db)?
            > 0
    {
        plan.blocked.push(
            "This judge is referenced by feedback that must be preserved."
                .into(),
        );
    }

    plan.inputs.insert(
        "judge".into(),
        json!([
            id,
            judge.number,
            judge.name,
            judge.institution_id,
            assignments
        ]),
    );

    Ok(Removal {
        plan,
        debates: affected,
        rounds: round_ids,
    })
}

pub(crate) async fn delete(
    Path((tid, id)): Path<(String, String)>,
    user: User<true>,
    Extension(tx): Extension<Sender<Msg>>,
    mut conn: Conn<true>,
    Form(form): Form<DeleteJudge>,
) -> StandardResponse {
    let db = &mut **conn;
    let t = Tournament::fetch(&tid, db)?;
    t.check_user_is_superuser(&user.id, db)?;
    let judge = judges::table
        .find(&id)
        .filter(judges::tournament_id.eq(&tid))
        .first::<Judge>(db)?;
    let removal = plan_removal(&t, &judge, db)?;
    let cancel = format!("/tournaments/{tid}/participants");
    let request = Review {
        deletion: true,

        title: format!("Delete judge {} (#{})", judge.name, judge.number),
        action: format!("/tournaments/{tid}/judges/{id}/delete"),
        cancel: cancel.clone(),
        fields: vec![],
        surface: Surface::Page,
        snapshot_version: form.snapshot_version.as_deref(),
    };
    if let Some(response) = request.check(removal.plan, &t, &user, db)? {
        return response;
    }
    let ids = removal
        .debates
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    DeletionSet::refresh(&ids, &t, db)?;
    for rid in removal.rounds {
        let _ = tx.send(Msg {
            tournament: t.clone(),
            inner: MsgContents::DrawUpdated(rid),
        });
    }
    let _ = tx.send(Msg {
        tournament: t,
        inner: MsgContents::ParticipantsUpdate,
    });
    see_other_ok(Redirect::to(&cancel))
}
