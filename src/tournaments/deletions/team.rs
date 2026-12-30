use axum::{Extension, extract::Path, response::Redirect};
use axum_extra::extract::Form;
use diesel::prelude::*;
use serde_json::json;
use tokio::sync::broadcast::Sender;

use super::{Delete, DeleteForm, DeletionSet, Result};
use crate::{
    auth::User,
    msg::{Msg, MsgContents},
    schema::{
        agg_speaker_results_of_debate, agg_team_results_of_debate, debates,
        feedback_of_teams, rounds, speaker_scores_of_ballot, team_availability,
        team_ranks_of_ballot, teams_of_debate,
    },
    state::Conn,
    tournaments::{
        Tournament,
        participants::{Speaker, TournamentParticipants},
        standings::compute::refresh_saved_standings,
        teams::Team,
    },
    util_resp::{FailureResponse, StandardResponse, see_other_ok},
};

impl Delete for Speaker {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        use crate::schema::{
            speaker_category_memberships as memberships, speaker_metrics,
            speaker_room_constraints, speaker_standings, speakers_of_team,
        };
        use crate::tournaments::rooms::SpeakerRoomConstraint;
        use diesel::dsl::exists;

        let mut plan = DeletionSet::default();
        let links = speakers_of_team::table
            .filter(speakers_of_team::speaker_id.eq(&self.id))
            .select((speakers_of_team::id, speakers_of_team::team_id))
            .load::<(String, String)>(db)?;
        if links.len() > 1 {
            plan.blocked.push(format!("{} also belongs to another team. Resolve the shared membership before deleting this team.", self.name));
            return Ok(plan);
        }
        if diesel::select(exists(
            speaker_scores_of_ballot::table
                .filter(speaker_scores_of_ballot::speaker_id.eq(&self.id)),
        ))
        .get_result::<bool>(db)?
            || diesel::select(exists(
                agg_speaker_results_of_debate::table.filter(
                    agg_speaker_results_of_debate::speaker_id.eq(&self.id),
                ),
            ))
            .get_result::<bool>(db)?
        {
            plan.blocked.push(format!(
                "{} has recorded scores or results and cannot be deleted.",
                self.name
            ));
            return Ok(plan);
        }
        plan.speakers.insert(self.id.clone());
        plan.inputs
            .insert(format!("speaker:{}", self.id), json!(self));
        for (id, team) in links {
            plan.inputs
                .insert(format!("membership:{id}"), json!([self.id, team]));
            plan.speakers_of_team.insert(id);
        }
        for pref in speaker_room_constraints::table
            .filter(speaker_room_constraints::speaker_id.eq(&self.id))
            .load::<SpeakerRoomConstraint>(db)?
        {
            if pref.tournament_id != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.merge(pref.collect_deletions(db)?);
        }
        for (id, tid, _, category) in memberships::table
            .filter(memberships::speaker_id.eq(&self.id))
            .load::<(String, String, String, String)>(db)?
        {
            if tid != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.inputs.insert(
                format!("speaker-category-membership:{id}"),
                json!([self.id, category]),
            );
            plan.speaker_category_memberships.insert(id);
        }
        for (id, tid, _, kind, value) in speaker_metrics::table
            .filter(speaker_metrics::speaker_id.eq(&self.id))
            .load::<(String, String, String, String, f32)>(db)?
        {
            if tid != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.inputs.insert(
                format!("speaker-metric:{id}"),
                json!([self.id, kind, value]),
            );
            plan.speaker_metrics.insert(id);
        }
        for (id, tid, _, rank) in speaker_standings::table
            .filter(speaker_standings::speaker_id.eq(&self.id))
            .load::<(String, String, String, i64)>(db)?
        {
            if tid != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.inputs.insert(
                format!("speaker-standing:{id}"),
                json!([self.id, rank]),
            );
            plan.speaker_standings.insert(id);
        }
        Ok(plan)
    }
}

impl Delete for Team {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        use crate::schema::{
            speakers_of_team, team_break_eligibility,
            team_clashes_of_judge as clashes, team_metrics, team_standings,
        };
        use crate::tournaments::categories::speaker::TeamBreakEligibility;
        let mut plan = DeletionSet::default();
        plan.teams.insert(self.id.clone());
        plan.inputs.insert(format!("team:{}", self.id), json!(self));
        for (tid, round_id, round, number, completed, published) in
            teams_of_debate::table
                .inner_join(debates::table.inner_join(rounds::table))
                .filter(teams_of_debate::team_id.eq(&self.id))
                .order((rounds::seq, debates::number))
                .select((
                    teams_of_debate::tournament_id,
                    rounds::id,
                    rounds::name,
                    debates::number,
                    rounds::completed,
                    rounds::results_published_at.is_not_null(),
                ))
                .load::<(String, String, String, i64, bool, bool)>(db)?
        {
            if tid != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            if completed || published {
                plan.blocked.push(format!(
                    "{round} · Debate {number}: this team is part of a completed or published draw."
                ));
            } else {
                plan.draw_blockers.push((round_id, format!(
                    "{round} · Debate {number}: replace this team in the draw before deleting it."
                )));
            }
        }
        if plan.is_blocked() {
            return Ok(plan);
        }
        for row in team_break_eligibility::table
            .filter(team_break_eligibility::team_id.eq(&self.id))
            .load::<TeamBreakEligibility>(db)?
        {
            if row.tournament_id != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.merge(row.collect_deletions(db)?);
        }
        for speaker in speakers_of_team::table
            .inner_join(crate::schema::speakers::table)
            .filter(speakers_of_team::team_id.eq(&self.id))
            .select(crate::schema::speakers::all_columns)
            .order(speakers_of_team::speaker_id)
            .load::<Speaker>(db)?
        {
            if speaker.tournament_id != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.merge(speaker.collect_deletions(db)?);
        }
        for (id, tid, _, judge_team) in clashes::table
            .filter(clashes::team_id.eq(&self.id))
            .select((
                clashes::id,
                clashes::tournament_id,
                clashes::team_id,
                clashes::judge_id,
            ))
            .load::<(String, String, String, String)>(db)?
        {
            if tid != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.inputs.insert(format!("clash:{id}"), json!(judge_team));
            plan.team_clashes_of_judge.insert(id);
        }
        for (id, tid, round, _, available) in team_availability::table
            .filter(team_availability::team_id.eq(&self.id))
            .load::<(String, String, String, String, bool)>(db)?
        {
            if tid != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.inputs.insert(
                format!("availability:{id}"),
                json!([round, available]),
            );
            plan.team_availability.insert(id);
        }
        for (id, tid, _, kind, value) in team_metrics::table
            .filter(team_metrics::team_id.eq(&self.id))
            .load::<(String, String, String, String, f32)>(db)?
        {
            if tid != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.inputs
                .insert(format!("metric:{id}"), json!([kind, value]));
            plan.team_metrics.insert(id);
        }
        for (id, tid, _, rank) in team_standings::table
            .filter(team_standings::team_id.eq(&self.id))
            .load::<(String, String, String, i64)>(db)?
        {
            if tid != self.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            plan.inputs.insert(format!("standing:{id}"), json!(rank));
            plan.team_standings.insert(id);
        }
        let historical = agg_team_results_of_debate::table
            .filter(agg_team_results_of_debate::team_id.eq(&self.id))
            .count()
            .get_result::<i64>(db)?
            + agg_speaker_results_of_debate::table
                .filter(agg_speaker_results_of_debate::team_id.eq(&self.id))
                .count()
                .get_result::<i64>(db)?
            + feedback_of_teams::table
                .filter(feedback_of_teams::team_id.eq(&self.id))
                .count()
                .get_result::<i64>(db)?;
        if historical != 0
            || diesel::select(diesel::dsl::exists(
                team_ranks_of_ballot::table
                    .filter(team_ranks_of_ballot::team_id.eq(&self.id)),
            ))
            .get_result::<bool>(db)?
            || diesel::select(diesel::dsl::exists(
                speaker_scores_of_ballot::table
                    .filter(speaker_scores_of_ballot::team_id.eq(&self.id)),
            ))
            .get_result::<bool>(db)?
        {
            plan.blocked.push(
                "Existing results, feedback or ballots reference this team."
                    .into(),
            );
        }
        Ok(plan)
    }
}

pub(crate) async fn remove(
    Path((tid, id)): Path<(String, String)>,
    user: User<true>,
    Extension(tx): Extension<Sender<Msg>>,
    mut conn: Conn<true>,
    Form(form): Form<DeleteForm>,
) -> StandardResponse {
    let t = Tournament::fetch(&tid, &mut *conn)?;
    t.check_user_is_superuser(&user.id, &mut *conn)?;
    let team = Team::fetch(&id, &tid, &mut *conn)?;
    let participants = TournamentParticipants::load(&tid, &mut *conn);
    let team_name = participants.canonical_name_of_team(&team);
    let mut plan = team.collect_deletions(&mut conn)?;
    let request = form.review(
        format!("Delete {team_name}"),
        format!("/tournaments/{tid}/teams/{id}/remove"),
        format!("/tournaments/{tid}/teams/{id}"),
        false,
    );
    if !plan.is_blocked() {
        plan.effects.push("Standings will be recalculated.".into());
    }
    if let Some(response) = request.check(plan, &t, &user, &mut conn)? {
        return response;
    }
    refresh_saved_standings(&t.id, &mut *conn)?;
    let _ = tx.send(Msg {
        tournament: t,
        inner: MsgContents::ParticipantsUpdate,
    });
    see_other_ok(Redirect::to(&format!("/tournaments/{tid}/participants")))
}
