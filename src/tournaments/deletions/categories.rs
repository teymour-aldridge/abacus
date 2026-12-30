use diesel::prelude::*;
use serde_json::json;

use super::{Delete, DeletionSet, Result};
use crate::{
    schema::{
        answers_of_feedback_from_judges, answers_of_feedback_from_teams,
        break_categories, rounds, speaker_category_implications,
        speaker_category_memberships, team_break_eligibility,
    },
    tournaments::{
        categories::{
            BreakCategory, EligibilityRule, SpeakerCategory,
            SpeakerCategoryImplication,
            speaker::{SpeakerCategoryMembership, TeamBreakEligibility},
        },
        feedback::FeedbackQuestion,
    },
};

fn in_scope(plan: &mut DeletionSet, expected: &str, actual: &str) -> bool {
    if expected == actual {
        return true;
    }
    plan.blocked
        .push("A dependency belongs to another tournament.".into());
    false
}

impl Delete for SpeakerCategory {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::default();
        plan.speaker_categories.insert(self.id.clone());
        plan.inputs
            .insert(format!("speaker-category:{}", self.id), json!(self));

        use speaker_category_memberships as memberships;
        for member in memberships::table
            .filter(memberships::category_id.eq(&self.id))
            .order(memberships::id)
            .load::<SpeakerCategoryMembership>(db)?
        {
            if in_scope(&mut plan, &self.tournament_id, &member.tournament_id) {
                plan.inputs.insert(
                    format!("speaker-category-membership:{}", member.id),
                    json!([member.speaker_id, member.category_id]),
                );
                plan.speaker_category_memberships.insert(member.id);
            }
        }

        use speaker_category_implications as links;
        for implication in links::table
            .filter(
                links::child_category_id
                    .eq(&self.id)
                    .or(links::parent_category_id.eq(&self.id)),
            )
            .order(links::id)
            .load::<SpeakerCategoryImplication>(db)?
        {
            if in_scope(
                &mut plan,
                &self.tournament_id,
                &implication.tournament_id,
            ) {
                plan.merge(implication.collect_deletions(db)?);
            }
        }

        for rule in break_categories::table
            .filter(break_categories::tournament_id.eq(&self.tournament_id))
            .order(break_categories::id)
            .load::<BreakCategory>(db)?
        {
            if let EligibilityRule::IfThresholdMet {
                included_categories,
                ..
            } = EligibilityRule::from_json_or_default(
                &rule.eligibility_rule_json,
            ) && included_categories.contains(&self.id)
            {
                plan.inputs.insert(
                    format!(
                        "speaker-category-break-rule:{}:{}",
                        self.id, rule.id
                    ),
                    json!(rule.eligibility_rule_json),
                );
                plan.blocked.push(format!(
                    "Remove this category from the {} break rule first.",
                    rule.name
                ));
            }
        }
        Ok(plan)
    }
}

impl Delete for SpeakerCategoryImplication {
    fn collect_deletions(
        &self,
        _db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::default();
        plan.speaker_category_implications.insert(self.id.clone());
        plan.inputs.insert(
            format!("speaker-category-implication:{}", self.id),
            json!([self.child_category_id, self.parent_category_id]),
        );
        Ok(plan)
    }
}

impl Delete for BreakCategory {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::default();
        plan.break_categories.insert(self.id.clone());
        plan.inputs
            .insert(format!("break-category:{}", self.id), json!(self));

        for row in team_break_eligibility::table
            .filter(team_break_eligibility::break_category_id.eq(&self.id))
            .order(team_break_eligibility::id)
            .load::<TeamBreakEligibility>(db)?
        {
            if in_scope(&mut plan, &self.tournament_id, &row.tournament_id) {
                plan.merge(row.collect_deletions(db)?);
            }
        }

        for (id, name) in rounds::table
            .filter(rounds::break_category.eq(&self.id))
            .order((rounds::seq, rounds::id))
            .select((rounds::id, rounds::name))
            .load::<(String, String)>(db)?
        {
            plan.inputs.insert(
                format!("break-category-round:{id}"),
                json!([self.id, name]),
            );
            plan.blocked.push(format!(
                "{name} uses this break category. Resolve that assignment first."
            ));
        }
        Ok(plan)
    }
}

impl Delete for TeamBreakEligibility {
    fn collect_deletions(
        &self,
        _db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::default();
        plan.team_break_eligibility.insert(self.id.clone());
        plan.inputs.insert(
            format!("team-break-eligibility:{}", self.id),
            json!([
                self.team_id,
                self.break_category_id,
                self.eligible,
                self.source,
                self.explanation
            ]),
        );
        Ok(plan)
    }
}

impl Delete for FeedbackQuestion {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<DeletionSet> {
        let mut plan = DeletionSet::default();
        plan.feedback_questions.insert(self.id.clone());
        plan.inputs
            .insert(format!("feedback-question:{}", self.id), json!(self));

        use answers_of_feedback_from_judges as judges;
        use answers_of_feedback_from_teams as teams;
        let judges = judges::table
            .filter(judges::question_id.eq(&self.id))
            .order(judges::id)
            .select(judges::id)
            .load::<String>(db)?;
        let teams = teams::table
            .filter(teams::question_id.eq(&self.id))
            .order(teams::id)
            .select(teams::id)
            .load::<String>(db)?;
        for (source, ids) in [("judges", judges), ("teams", teams)] {
            if !ids.is_empty() {
                plan.blocked.push(format!(
                    "Cannot delete: {} dependent records in answers of feedback from {source} must be preserved.",
                    ids.len()
                ));
                plan.inputs.insert(
                    format!("feedback-question-{source}-answers:{}", self.id),
                    json!(ids),
                );
            }
        }
        Ok(plan)
    }
}
