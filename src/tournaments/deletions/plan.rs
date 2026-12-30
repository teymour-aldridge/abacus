use super::Result;
use crate::{schema::*, util_resp::FailureResponse};
use diesel::prelude::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) trait Delete {
    fn collect_deletions(
        &self,
        conn: &mut SqliteConnection,
    ) -> Result<DeletionSet>;
}

macro_rules! deletion_tables {
    ($($table:ident => $label:literal),+ $(,)?) => {
        #[derive(Default,Serialize)]
        pub(crate) struct DeletionSet {
            $(#[serde(skip_serializing_if="BTreeSet::is_empty")]
            pub(super) $table:BTreeSet<String>,)+
            pub(super) detach_rooms:BTreeMap<String,String>,
            pub(super) reopen:BTreeSet<String>,

            pub(in crate::tournaments) effects:Vec<String>,
            pub(super) blocked:Vec<String>,
            pub(super) draw_blockers:Vec<(String,String)>,
            pub(in crate::tournaments) inputs:BTreeMap<String,serde_json::Value>,
        }

        impl DeletionSet {
            pub(in crate::tournaments) fn merge(&mut self,mut other:Self) {
                $(self.$table.append(&mut other.$table);)+
                self.detach_rooms.append(&mut other.detach_rooms);
                self.reopen.append(&mut other.reopen);

                for effect in other.effects { if !self.effects.contains(&effect) { self.effects.push(effect); } }
                self.inputs.append(&mut other.inputs);
                for blocker in other.blocked { if !self.blocked.contains(&blocker) { self.blocked.push(blocker); } }
                self.draw_blockers.append(&mut other.draw_blockers);
            }

            pub(super) fn deletion_items(&self, tid: &str, db: &mut SqliteConnection) -> Result<Vec<(&'static str, Vec<String>)>> {
                let mut items = Vec::new();
                $(if !self.$table.is_empty() {
                    let details = super::items::$table(&self.$table, tid, db)?;
                    items.push(($label, details));
                })+
                Ok(items)
            }

            pub(super) fn is_blocked(&self)->bool {
                !self.blocked.is_empty() || !self.draw_blockers.is_empty()
            }

            pub(super) fn execute(&self,conn:&mut SqliteConnection)->Result<()> {
                if self.is_blocked(){return Err(FailureResponse::NotFound(()));}
                for (debate,room) in &self.detach_rooms {
                    let n=diesel::update(debates::table.find(debate).filter(debates::room_id.eq(room)))
                        .set(debates::room_id.eq(None::<String>)).execute(conn)?;
                    if n!=1 {return Err(FailureResponse::NotFound(()));}
                }
                $(if !self.$table.is_empty() {
                    let ids=self.$table.iter().collect::<Vec<_>>();
                    for chunk in ids.chunks(500) {
                        let n=diesel::delete($table::table.filter($table::id.eq_any(chunk.iter().copied()))).execute(conn)?;
                        if n!=chunk.len() {return Err(FailureResponse::NotFound(()));}
                    }
                })+
                Ok(())
            }
        }
    }
}

deletion_tables! {
    speaker_scores_of_ballot => "Speaker scores",
    team_ranks_of_ballot => "Team ranks",
    ballots => "Ballot versions",
    agg_speaker_results_of_debate => "Speaker results",
    agg_team_results_of_debate => "Team results",
    judges_of_debate => "Judge assignments",
    teams_of_debate => "Team assignments",
    debates => "Debates",
    judge_availability => "Round availability",
    judge_stated_eligibility => "Stated eligibility",
    judge_clashes_of_judge => "Judge clashes",
    team_clashes_of_judge => "Team clashes",
    team_availability => "Team availability",
    team_metrics => "Team metrics",
    team_standings => "Team standings",
    speakers_of_team => "Team memberships",
    team_break_eligibility => "Break eligibility",
    speaker_category_memberships => "Speaker category memberships",
    speaker_category_implications => "Category implications",
    speaker_categories => "Speaker categories",
    break_categories => "Break categories",
    judge_room_constraints => "Judge room preferences",
    speaker_room_constraints => "Speaker room preferences",
    speaker_metrics => "Speaker metrics",
    speaker_standings => "Speaker standings",
    speakers => "Speakers",
    rooms_of_category => "Room memberships",
    room_categories => "Room categories",
    rooms => "Rooms",
    feedback_questions => "Feedback questions",
    teams => "Teams",
    judges => "Judge profile and private link",
}
