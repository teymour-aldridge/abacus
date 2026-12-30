use super::{Delete, DeletionSet, Result};
use crate::{
    schema::{
        agg_speaker_results_of_debate as speaker_results,
        agg_team_results_of_debate as team_results, ballots, debates,
        feedback_of_judges, feedback_of_teams, rounds,
        speaker_scores_of_ballot, team_ranks_of_ballot,
    },
    tournaments::{
        Tournament,
        participants::DebateJudge,
        rounds::{
            Round,
            ballots::{BallotMetadata, BallotScore, BallotTeamRank},
            draws::{DebateRepr, DebateTeam, RoundDrawRepr},
        },
    },
    util_resp::FailureResponse,
};
use diesel::prelude::*;
use serde_json::json;

impl Delete for BallotMetadata {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::default();
        let scores = speaker_scores_of_ballot::table
            .filter(speaker_scores_of_ballot::ballot_id.eq(&self.id))
            .order(speaker_scores_of_ballot::id)
            .load::<BallotScore>(db)?;
        let ranks = team_ranks_of_ballot::table
            .filter(team_ranks_of_ballot::ballot_id.eq(&self.id))
            .order(team_ranks_of_ballot::id)
            .load::<BallotTeamRank>(db)?;
        if scores.iter().any(|s| s.tournament_id != self.tournament_id)
            || ranks.iter().any(|r| r.tournament_id != self.tournament_id)
        {
            return Err(crate::util_resp::FailureResponse::NotFound(()));
        }
        plan.inputs.insert(
            format!("ballot:{}", self.id),
            json!([self.debate_id, self.judge_id, self.version, scores, ranks]),
        );
        plan.speaker_scores_of_ballot
            .extend(scores.into_iter().map(|s| s.id));
        plan.team_ranks_of_ballot
            .extend(ranks.into_iter().map(|r| r.id));
        plan.ballots.insert(self.id.clone());
        Ok(plan)
    }
}

impl DeletionSet {
    pub(in crate::tournaments) fn remove_panel_member(
        &mut self,
        assignment: &DebateJudge,
    ) {
        self.judges_of_debate.insert(assignment.id.clone());
        self.inputs
            .insert(format!("panel:{}", assignment.id), json!(assignment));
    }
    pub(in crate::tournaments) fn for_assignment(
        tid: &str,
        debate: &str,
        judge: Option<&str>,
        invalidate_ballots: bool,
        db: &mut SqliteConnection,
    ) -> Result<Self> {
        let d = DebateRepr::try_fetch(debate, db)?;
        if d.debate.tournament_id != tid {
            return Err(FailureResponse::NotFound(()));
        }
        Self::debate_dependencies(&d, judge, invalidate_ballots, db)
    }

    fn debate_dependencies(
        d: &DebateRepr,
        judge: Option<&str>,
        invalidate_ballots: bool,
        db: &mut SqliteConnection,
    ) -> Result<Self> {
        let tid = &d.debate.tournament_id;
        let debate = d.debate.id.as_str();
        let round = Round::fetch(tid, &d.debate.round_id, db)?;
        let mut plan = RoundResults(&round).collect_deletions(db)?;
        if plan.reopen.is_empty() {
            plan.check_feedback(&round, &[debate], db)?;
            plan.inputs.insert(
                format!("draw:{debate}"),
                json!([round.id, d.draw_context()]),
            );
        }
        let mut query = ballots::table
            .filter(ballots::debate_id.eq(debate))
            .into_boxed();
        if let Some(id) = judge {
            query = query.filter(ballots::judge_id.eq(id));
        }

        for ballot in query
            .order((ballots::judge_id, ballots::version.desc()))
            .load::<BallotMetadata>(db)?
        {
            if &ballot.tournament_id != tid {
                return Err(FailureResponse::NotFound(()));
            }
            if !invalidate_ballots {
                plan.inputs.insert(
                    format!("retained:{}", ballot.id),
                    json!([ballot.judge_id, ballot.version]),
                );
                continue;
            }

            plan.merge(ballot.collect_deletions(db)?);
        }
        Ok(plan)
    }

    fn check_feedback(
        &mut self,
        round: &Round,
        ids: &[&str],
        db: &mut SqliteConnection,
    ) -> Result<()> {
        if feedback_of_teams::table
            .filter(feedback_of_teams::debate_id.eq_any(ids))
            .count()
            .get_result::<i64>(db)?
            != 0
            || feedback_of_judges::table
                .filter(feedback_of_judges::debate_id.eq_any(ids))
                .count()
                .get_result::<i64>(db)?
                != 0
        {
            self.blocked.push(format!("{}: resolve existing feedback before editing these assignments or results.",round.name));
        }
        Ok(())
    }
}

impl Delete for RoundDrawRepr {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::default();
        let round = &self.round;
        if round.completed || round.results_published_at.is_some() {
            plan.blocked
                .push("Reopen the round before regenerating its draw.".into());
            return Ok(plan);
        }
        plan.inputs.insert(
            "draw-round".into(),
            json!([
                round.id,
                round.draw_status,
                round.draw_released_at,
                round.kind,
                round.break_category()
            ]),
        );
        for d in &self.debates {
            if d.debate.tournament_id != round.tournament_id
                || d.debate.round_id != round.id
            {
                return Err(FailureResponse::NotFound(()));
            }
            plan.merge(DeletionSet::debate_dependencies(d, None, true, db)?);
            plan.debates.insert(d.debate.id.clone());
            plan.inputs
                .insert(format!("debate:{}", d.debate.id), json!(d.debate));
            for slot in &d.teams_of_debate {
                if slot.tournament_id != round.tournament_id {
                    return Err(FailureResponse::NotFound(()));
                }
                plan.remove_team_assignment(slot);
            }
            for assignment in &d.judges_of_debate {
                if assignment.tournament_id != round.tournament_id {
                    return Err(FailureResponse::NotFound(()));
                }
                plan.remove_panel_member(assignment);
            }
        }
        if diesel::select(diesel::dsl::exists(
            team_results::table
                .filter(team_results::debate_id.eq_any(&plan.debates)),
        ))
        .get_result::<bool>(db)?
            || diesel::select(diesel::dsl::exists(
                speaker_results::table
                    .filter(speaker_results::debate_id.eq_any(&plan.debates)),
            ))
            .get_result::<bool>(db)?
        {
            plan.blocked.push(
                "Resolve existing results before regenerating this draw."
                    .into(),
            );
        }
        Ok(plan)
    }
}

impl DeletionSet {
    fn remove_team_assignment(&mut self, slot: &DebateTeam) {
        self.teams_of_debate.insert(slot.id.clone());
        self.inputs.insert(format!("slot:{}", slot.id), json!(slot));
    }
}

pub(in crate::tournaments) struct RoundResults<'a>(pub &'a Round);

impl Delete for RoundResults<'_> {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let r = self.0;
        let rid = &r.id;
        let mut plan = DeletionSet::default();
        let t = Tournament::fetch(&r.tournament_id, db)?;
        plan.inputs.insert(
            format!("round:{rid}"),
            json!([
                r.seq,
                r.kind,
                r.completed,
                r.results_published_at,
                r.draw_status,
                t.teams_per_side,
                t.pool_ballot_setup,
                t.elim_ballot_setup
            ]),
        );
        if !r.completed && r.results_published_at.is_none() {
            return Ok(plan);
        }
        let all = debates::table
            .filter(debates::round_id.eq(rid))
            .select(debates::id)
            .order(debates::id)
            .load::<String>(db)?;
        let ids = all.iter().map(String::as_str).collect::<Vec<_>>();
        plan.check_feedback(r, &ids, db)?;
        for did in &all {
            let d = DebateRepr::try_fetch(did, db)?;
            if d.debate.tournament_id != r.tournament_id {
                return Err(FailureResponse::NotFound(()));
            }
            let versions = ballots::table
                .filter(ballots::debate_id.eq(did))
                .select((ballots::id, ballots::version))
                .order(ballots::id)
                .load::<(String, i64)>(db)?;
            plan.inputs.insert(
                format!("draw:{did}"),
                json!([rid, d.draw_context(), versions]),
            );
        }
        let later = debates::table
            .inner_join(rounds::table)
            .filter(rounds::tournament_id.eq(&t.id))
            .filter(rounds::seq.gt(r.seq))
            .select(rounds::name)
            .distinct()
            .order(rounds::name)
            .load::<String>(db)?;
        if !later.is_empty() {
            plan.blocked.push(format!(
                "Resolve later draws first: {}.",
                later.join(", ")
            ));
        }
        let teams = team_results::table
            .filter(team_results::debate_id.eq_any(&all))
            .select(team_results::id)
            .order(team_results::id)
            .load::<String>(db)?;
        let speakers = speaker_results::table
            .filter(speaker_results::debate_id.eq_any(&all))
            .select(speaker_results::id)
            .order(speaker_results::id)
            .load::<String>(db)?;
        plan.inputs
            .insert(format!("results:{rid}"), json!([all, teams, speakers]));
        plan.effects.push(format!("{}: {}reopen, remove {} team and {} speaker results and refresh standings. Complete and publish again separately.",
                r.name, if r.results_published_at.is_some() { "unpublish, " } else { "" }, teams.len(), speakers.len()));
        plan.agg_team_results_of_debate.extend(teams);
        plan.agg_speaker_results_of_debate.extend(speakers);
        plan.reopen.insert(rid.clone());
        Ok(plan)
    }
}

impl Delete for DebateTeam {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::for_assignment(
            &self.tournament_id,
            &self.debate_id,
            None,
            true,
            db,
        )?;
        plan.remove_team_assignment(self);
        Ok(plan)
    }
}

impl Delete for DebateJudge {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::for_assignment(
            &self.tournament_id,
            &self.debate_id,
            Some(&self.judge_id),
            true,
            db,
        )?;
        plan.remove_panel_member(self);
        Ok(plan)
    }
}
