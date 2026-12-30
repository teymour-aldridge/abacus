use diesel::prelude::*;
use serde_json::json;

use crate::{
    schema::{
        debates, judge_room_constraints, room_categories, rooms,
        rooms_of_category, rounds, speaker_room_constraints,
    },
    tournaments::rooms::{
        JudgeRoomConstraint, Room, RoomCategory, RoomsOfRoomCategory,
        SpeakerRoomConstraint,
    },
};

use super::Delete;

impl super::Delete for Room {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> super::Result<super::DeletionSet> {
        let mut plan = super::DeletionSet::default();
        plan.rooms.insert(self.id.clone());

        let assigned = debates::table
            .inner_join(rounds::table)
            .filter(debates::room_id.eq(&self.id))
            .order(debates::id)
            .select((
                debates::id,
                debates::tournament_id,
                debates::number,
                rounds::id,
                rounds::name,
                rounds::completed,
                rounds::results_published_at.is_not_null(),
                rounds::draw_status,
            ))
            .load::<(String, String, i64, String, String, bool, bool, String)>(
                db,
            )?;
        let mut scoped_assignments = Vec::new();
        for (id, tid, number, rid, name, completed, published, status) in
            assigned
        {
            if tid != self.tournament_id {
                plan.blocked
                    .push("A dependency belongs to another tournament.".into());
                continue;
            }
            if completed || published {
                plan.blocked.push(format!("{name} · debate {number}: this room appears in historical results."));
            } else if status.starts_with("released") {
                plan.blocked.push(format!("{name} · debate {number}: reassign the room in the released draw first."));
            } else {
                plan.detach_rooms.insert(id.clone(), self.id.clone());
            }
            scoped_assignments
                .push((id, number, rid, name, completed, published, status));
        }
        plan.inputs.insert(
            format!("rooms:{}", self.id),
            json!([self, scoped_assignments]),
        );
        for link in rooms_of_category::table
            .filter(rooms_of_category::room_id.eq(&self.id))
            .order(rooms_of_category::id)
            .load::<RoomsOfRoomCategory>(db)?
        {
            plan.merge(link.collect_deletions(db)?);
        }
        Ok(plan)
    }
}

impl super::Delete for RoomCategory {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> super::Result<super::DeletionSet> {
        let mut plan = constraint_plans(&self.id, &self.tournament_id, db)?;
        plan.room_categories.insert(self.id.clone());
        plan.inputs
            .insert(format!("room_categories:{}", self.id), json!(self));
        for link in rooms_of_category::table
            .filter(rooms_of_category::category_id.eq(&self.id))
            .order(rooms_of_category::id)
            .load::<RoomsOfRoomCategory>(db)?
        {
            plan.merge(link.collect_deletions(db)?);
        }
        Ok(plan)
    }
}

impl super::Delete for RoomsOfRoomCategory {
    fn collect_deletions(
        &self,
        db: &mut SqliteConnection,
    ) -> super::Result<super::DeletionSet> {
        let tid = room_categories::table
            .find(&self.category_id)
            .select(room_categories::tournament_id)
            .first::<String>(db)?;
        let room_tid = rooms::table
            .find(&self.room_id)
            .select(rooms::tournament_id)
            .first::<String>(db)?;
        let mut plan = super::DeletionSet::default();
        if room_tid != tid {
            plan.blocked
                .push("A dependency belongs to another tournament.".into());
            return Ok(plan);
        }
        plan.merge(constraint_plans(&self.id, &tid, db)?);
        plan.rooms_of_category.insert(self.id.clone());
        plan.inputs
            .insert(format!("rooms_of_category:{}", self.id), json!(self));
        Ok(plan)
    }
}

fn constraint_plans(
    category: &str,
    tid: &str,
    db: &mut SqliteConnection,
) -> super::Result<super::DeletionSet> {
    let mut plan = super::DeletionSet::default();
    for constraint in judge_room_constraints::table
        .filter(judge_room_constraints::category_id.eq(category))
        .order(judge_room_constraints::id)
        .load::<JudgeRoomConstraint>(db)?
    {
        if constraint.tournament_id == tid {
            plan.merge(constraint.collect_deletions(db)?);
        } else {
            plan.blocked
                .push("A dependency belongs to another tournament.".into());
        }
    }
    for constraint in speaker_room_constraints::table
        .filter(speaker_room_constraints::category_id.eq(category))
        .order(speaker_room_constraints::id)
        .load::<SpeakerRoomConstraint>(db)?
    {
        if constraint.tournament_id == tid {
            plan.merge(constraint.collect_deletions(db)?);
        } else {
            plan.blocked
                .push("A dependency belongs to another tournament.".into());
        }
    }
    Ok(plan)
}

impl super::Delete for JudgeRoomConstraint {
    fn collect_deletions(
        &self,
        _: &mut SqliteConnection,
    ) -> super::Result<super::DeletionSet> {
        let mut plan = super::DeletionSet::default();
        plan.judge_room_constraints.insert(self.id.clone());
        plan.inputs
            .insert(format!("judge_room_constraints:{}", self.id), json!(self));
        Ok(plan)
    }
}

impl super::Delete for SpeakerRoomConstraint {
    fn collect_deletions(
        &self,
        _: &mut SqliteConnection,
    ) -> super::Result<super::DeletionSet> {
        let mut plan = super::DeletionSet::default();
        plan.speaker_room_constraints.insert(self.id.clone());
        plan.inputs.insert(
            format!("speaker_room_constraints:{}", self.id),
            json!(self),
        );
        Ok(plan)
    }
}
