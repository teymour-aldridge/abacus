use crate::tournaments::deletions::{Delete, DeleteForm};
use crate::{
    auth::User,
    schema::{
        judge_room_constraints, judges, room_categories,
        speaker_room_constraints, speakers,
    },
    state::Conn,
    tournaments::{
        Tournament,
        participants::{Judge, Speaker},
        rooms::{JudgeRoomConstraint, RoomCategory, SpeakerRoomConstraint},
    },
    ui::response::{ModalQuery, after_edit, form_page},
    util_resp::{FailureResponse, StandardResponse},
};
use axum::{
    Form,
    extract::{Path, Query},
};
use diesel::prelude::*;
use hypertext::prelude::*;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq)]
enum ParticipantType {
    Speaker,
    Judge,
}

impl ParticipantType {
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "speaker" | "speakers" => Some(ParticipantType::Speaker),
            "judge" | "judges" => Some(ParticipantType::Judge),
            _ => None,
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            ParticipantType::Speaker => "speaker",
            ParticipantType::Judge => "judge",
        }
    }
}

#[derive(Deserialize)]
pub struct MoveConstraintForm {
    category_id: String,
    direction: String,
}

#[derive(Deserialize)]
pub struct AddConstraintForm {
    category_id: String,
}

#[derive(Deserialize)]
pub struct RemoveConstraintForm {
    #[serde(flatten)]
    deletion: DeleteForm,
    category_id: String,
}

struct ConstraintsOfSpeaker {
    active_constraints: Vec<(RoomCategory, i64)>,
    available_categories: Vec<RoomCategory>,
    all_categories: Vec<RoomCategory>,
}

fn fetch_speaker_constraints(
    speaker_id: &str,
    tid: &str,
    conn: &mut SqliteConnection,
) -> Result<ConstraintsOfSpeaker, FailureResponse> {
    let all_categories = room_categories::table
        .filter(room_categories::tournament_id.eq(tid))
        .load::<RoomCategory>(conn)
        .map_err(FailureResponse::from)?;

    let constraints = speaker_room_constraints::table
        .filter(speaker_room_constraints::tournament_id.eq(tid))
        .filter(speaker_room_constraints::speaker_id.eq(speaker_id))
        .order_by(speaker_room_constraints::pref.asc())
        .load::<SpeakerRoomConstraint>(conn)
        .map_err(FailureResponse::from)?;

    let constrained_cat_ids: std::collections::HashSet<String> =
        constraints.iter().map(|c| c.category_id.clone()).collect();

    let available_categories: Vec<RoomCategory> = all_categories
        .iter()
        .filter(|c| !constrained_cat_ids.contains(&c.id))
        .cloned()
        .collect();

    let active_constraints: Vec<(RoomCategory, i64)> = constraints
        .iter()
        .filter_map(|c| {
            all_categories
                .iter()
                .find(|cat| cat.id == c.category_id)
                .map(|cat| (cat.clone(), c.pref))
        })
        .collect();

    Ok(ConstraintsOfSpeaker {
        active_constraints,
        available_categories,
        all_categories,
    })
}

fn fetch_judge_constraints(
    judge_id: &str,
    tid: &str,
    conn: &mut SqliteConnection,
) -> Result<ConstraintsOfSpeaker, FailureResponse> {
    let all_categories = room_categories::table
        .filter(room_categories::tournament_id.eq(tid))
        .load::<RoomCategory>(conn)
        .map_err(FailureResponse::from)?;

    let constraints = judge_room_constraints::table
        .filter(judge_room_constraints::tournament_id.eq(tid))
        .filter(judge_room_constraints::judge_id.eq(judge_id))
        .order_by(judge_room_constraints::pref.asc())
        .load::<JudgeRoomConstraint>(conn)
        .map_err(FailureResponse::from)?;

    let constrained_cat_ids: std::collections::HashSet<String> =
        constraints.iter().map(|c| c.category_id.clone()).collect();

    let available_categories: Vec<RoomCategory> = all_categories
        .iter()
        .filter(|c| !constrained_cat_ids.contains(&c.id))
        .cloned()
        .collect();

    let active_constraints: Vec<(RoomCategory, i64)> = constraints
        .iter()
        .filter_map(|c| {
            all_categories
                .iter()
                .find(|cat| cat.id == c.category_id)
                .map(|cat| (cat.clone(), c.pref))
        })
        .collect();

    Ok(ConstraintsOfSpeaker {
        active_constraints,
        available_categories,
        all_categories,
    })
}

pub async fn manage_constraints_page(
    Path((tid, participant_type, participant_id)): Path<(
        String,
        String,
        String,
    )>,
    user: User<true>,
    mut conn: Conn<true>,
    Query(query): Query<ModalQuery>,
) -> StandardResponse {
    let ptype = ParticipantType::from_str(&participant_type)
        .ok_or_else(|| FailureResponse::NotFound(()))?;

    let tournament = Tournament::fetch(&tid, &mut *conn)?;
    tournament.check_user_is_superuser(&user.id, &mut *conn)?;

    let (participant_name, constraint_data) = match ptype {
        ParticipantType::Speaker => {
            let speaker = speakers::table
                .filter(speakers::id.eq(&participant_id))
                .filter(speakers::tournament_id.eq(&tid))
                .first::<Speaker>(&mut *conn)
                .map_err(FailureResponse::from)?;
            let data =
                fetch_speaker_constraints(&participant_id, &tid, &mut *conn)?;
            (speaker.name, data)
        }
        ParticipantType::Judge => {
            let judge = judges::table
                .filter(judges::id.eq(&participant_id))
                .filter(judges::tournament_id.eq(&tid))
                .first::<Judge>(&mut *conn)
                .map_err(FailureResponse::from)?;
            let data =
                fetch_judge_constraints(&participant_id, &tid, &mut *conn)?;
            (judge.name, data)
        }
    };

    form_page(
        query,
        "Room preferences",
        &format!("/tournaments/{tid}/participants"),
        &tournament,
        user,
        maud! {
        p class="badge text-bg-secondary" { "Restricted: Tournament organisers" }
                    div class="container-fluid px-3 px-md-4 py-3" {
                        // Header
                        div class="d-flex flex-column flex-sm-row justify-content-between align-items-start align-items-sm-center gap-2 border-bottom pb-3 mb-4" {
                            div {
                                h6 class="text-uppercase text-muted mb-1 small fw-bold" { "Room Constraints" }
                                h2 class="h5 fw-bold mb-0" {
                                    (match ptype {
                                        ParticipantType::Speaker => "Speaker: ",
                                        ParticipantType::Judge => "Judge: ",
                                    })
                                    (participant_name)
                                }
                            }
                            a href=(format!("/tournaments/{}/participants", tid)) class="btn btn-outline-secondary btn-sm" { "← Back" }
                        }

                        // Instructions
                        div class="alert alert-info mb-4" {
                            h6 class="alert-heading mb-2" { "How to manage room constraints:" }
                            ol class="mb-0 ps-3 small" {
                                li { "Add room categories from the list below" }
                                li { "Reorder them using ↑↓ buttons" }
                                li { "Top priority = most preferred room" }
                                li { "Changes are saved automatically" }
                            }
                        }

                        // Active Constraints Section
                        div class="mb-4" {
                            h5 class="mb-3 fw-bold" { "Room Preferences (in order)" }

                            div class="list-group mb-3" {
                                @if constraint_data.active_constraints.is_empty() {
                                    div class="list-group-item text-muted text-center py-4 fst-italic" {
                                        "No room preferences set. Add categories below."
                                    }
                                } @else {
                                    @for (i, (cat, _)) in constraint_data.active_constraints.iter().enumerate() {
                                        div class="list-group-item d-flex align-items-center gap-2 p-2 p-sm-3" {
                                            // Priority number
                                            span class="badge bg-primary rounded-circle d-flex align-items-center justify-content-center" style="width: 32px; height: 32px; flex-shrink: 0;" {
                                                (i + 1)
                                            }

                                            // Category info
                                            div class="flex-grow-1 min-width-0" {
                                                div class="fw-bold text-truncate" { (cat.private_name) }
                                                div class="text-muted small text-truncate" { (cat.public_name) }
                                            }

                                            // Controls
                                            div class="d-flex gap-1 flex-shrink-0" {
                                                form method="post" action=(format!("/tournaments/{}/participants/{}/{}/constraints/move", tid, ptype.as_str(), participant_id)) hx-post=(format!("/tournaments/{}/participants/{}/{}/constraints/move", tid, ptype.as_str(), participant_id).to_string()+"?modal=true") hx-target="#ui-modal" hx-swap="innerHTML" class="d-inline" {
                                                    input type="hidden" name="category_id" value=(cat.id);
                                                    input type="hidden" name="direction" value="up";
                                                    button
                                                        type="submit"
                                                        class="btn btn-sm btn-outline-secondary"
                                                        title="Move up"
                                                        disabled[i == 0]
                                                    {
                                                        "↑"
                                                    }
                                                }
                                                form method="post" action=(format!("/tournaments/{}/participants/{}/{}/constraints/move", tid, ptype.as_str(), participant_id)) hx-post=(format!("/tournaments/{}/participants/{}/{}/constraints/move", tid, ptype.as_str(), participant_id).to_string()+"?modal=true") hx-target="#ui-modal" hx-swap="innerHTML" class="d-inline" {
                                                    input type="hidden" name="category_id" value=(cat.id);
                                                    input type="hidden" name="direction" value="down";
                                                    button
                                                        type="submit"
                                                        class="btn btn-sm btn-outline-secondary"
                                                        title="Move down"
                                                        disabled[i == constraint_data.active_constraints.len() - 1]
                                                    {
                                                        "↓"
                                                    }
                                                }
                                                form method="post" action=(format!("/tournaments/{}/participants/{}/{}/constraints/remove", tid, ptype.as_str(), participant_id)) hx-post=(format!("/tournaments/{}/participants/{}/{}/constraints/remove", tid, ptype.as_str(), participant_id).to_string()+"?modal=true") hx-target="#ui-modal" hx-swap="innerHTML" class="d-inline" {
                                                    input type="hidden" name="category_id" value=(cat.id);
                                                    button type="submit" class="btn btn-sm btn-outline-danger" title="Remove" {
                                                        "✕"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // Available Categories Section
                        div class="mb-4" {
                            h5 class="mb-3 fw-bold" { "Available Room Categories" }

                            @if constraint_data.available_categories.is_empty() && !constraint_data.all_categories.is_empty() {
                                div class="alert alert-success small" {
                                    "All categories have been added to preferences."
                                }
                            }
                            @else if constraint_data.all_categories.is_empty() {
                                div class="alert alert-warning small" {
                                    "No room categories defined. Please create categories first."
                                }
                            }
                            @else {
                                div class="list-group" {
                                    @for cat in &constraint_data.available_categories {
                                        div class="list-group-item d-flex align-items-center gap-2 p-2 p-sm-3" {
                                            div class="flex-grow-1 min-width-0" {
                                                div class="fw-bold text-truncate" { (cat.private_name) }
                                                div class="text-muted small text-truncate" { (cat.public_name) }
                                            }
                                            form method="post" action=(format!("/tournaments/{}/participants/{}/{}/constraints/add", tid, ptype.as_str(), participant_id)) hx-post=(format!("/tournaments/{}/participants/{}/{}/constraints/add", tid, ptype.as_str(), participant_id).to_string()+"?modal=true") hx-target="#ui-modal" hx-swap="innerHTML" class="d-inline" {
                                                input type="hidden" name="category_id" value=(cat.id);
                                                button type="submit" class="btn btn-sm btn-primary flex-shrink-0" {
                                                    "+ Add"
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
            },
        false,
    )
}

pub async fn move_constraint(
    Path((tid, participant_type, participant_id)): Path<(
        String,
        String,
        String,
    )>,
    user: User<true>,
    mut conn: Conn<true>,
    Query(query): Query<ModalQuery>,
    Form(form): Form<MoveConstraintForm>,
) -> StandardResponse {
    let ptype = ParticipantType::from_str(&participant_type)
        .ok_or_else(|| FailureResponse::NotFound(()))?;

    let tournament = Tournament::fetch(&tid, &mut *conn)?;
    tournament.check_user_is_superuser(&user.id, &mut *conn)?;
    require_resources(
        ptype,
        &tid,
        &participant_id,
        &form.category_id,
        &mut *conn,
    )?;

    conn.transaction(|conn| {
        match ptype {
            ParticipantType::Speaker => {
                let constraints = speaker_room_constraints::table
                    .filter(speaker_room_constraints::tournament_id.eq(&tid))
                    .filter(
                        speaker_room_constraints::speaker_id
                            .eq(&participant_id),
                    )
                    .order_by(speaker_room_constraints::pref.asc())
                    .load::<SpeakerRoomConstraint>(conn)?;

                if let Some(pos) = constraints
                    .iter()
                    .position(|c| c.category_id == form.category_id)
                {
                    let new_pos = match form.direction.as_str() {
                        "up" if pos > 0 => pos - 1,
                        "down" if pos < constraints.len() - 1 => pos + 1,
                        _ => pos,
                    };

                    if new_pos != pos {
                        let pref_a = constraints[pos].pref;
                        let pref_b = constraints[new_pos].pref;
                        let temp = constraints.last().unwrap().pref + 1;

                        diesel::update(speaker_room_constraints::table)
                            .filter(
                                speaker_room_constraints::id
                                    .eq(&constraints[pos].id),
                            )
                            .set(speaker_room_constraints::pref.eq(temp))
                            .execute(conn)?;

                        diesel::update(speaker_room_constraints::table)
                            .filter(
                                speaker_room_constraints::id
                                    .eq(&constraints[new_pos].id),
                            )
                            .set(speaker_room_constraints::pref.eq(pref_a))
                            .execute(conn)?;
                        diesel::update(speaker_room_constraints::table)
                            .filter(
                                speaker_room_constraints::id
                                    .eq(&constraints[pos].id),
                            )
                            .set(speaker_room_constraints::pref.eq(pref_b))
                            .execute(conn)?;
                    }
                }
            }
            ParticipantType::Judge => {
                let constraints = judge_room_constraints::table
                    .filter(judge_room_constraints::tournament_id.eq(&tid))
                    .filter(
                        judge_room_constraints::judge_id.eq(&participant_id),
                    )
                    .order_by(judge_room_constraints::pref.asc())
                    .load::<JudgeRoomConstraint>(conn)?;

                if let Some(pos) = constraints
                    .iter()
                    .position(|c| c.category_id == form.category_id)
                {
                    let new_pos = match form.direction.as_str() {
                        "up" if pos > 0 => pos - 1,
                        "down" if pos < constraints.len() - 1 => pos + 1,
                        _ => pos,
                    };

                    if new_pos != pos {
                        let pref_a = constraints[pos].pref;
                        let pref_b = constraints[new_pos].pref;
                        let temp = constraints.last().unwrap().pref + 1;

                        diesel::update(judge_room_constraints::table)
                            .filter(
                                judge_room_constraints::id
                                    .eq(&constraints[pos].id),
                            )
                            .set(judge_room_constraints::pref.eq(temp))
                            .execute(conn)?;

                        diesel::update(judge_room_constraints::table)
                            .filter(
                                judge_room_constraints::id
                                    .eq(&constraints[new_pos].id),
                            )
                            .set(judge_room_constraints::pref.eq(pref_a))
                            .execute(conn)?;
                        diesel::update(judge_room_constraints::table)
                            .filter(
                                judge_room_constraints::id
                                    .eq(&constraints[pos].id),
                            )
                            .set(judge_room_constraints::pref.eq(pref_b))
                            .execute(conn)?;
                    }
                }
            }
        }

        Ok::<(), diesel::result::Error>(())
    })
    .map_err(FailureResponse::from)?;

    after_edit(query, format!("/tournaments/{tid}/participants"))
}

pub async fn add_constraint(
    Path((tid, participant_type, participant_id)): Path<(
        String,
        String,
        String,
    )>,
    user: User<true>,
    mut conn: Conn<true>,
    Query(query): Query<ModalQuery>,
    Form(form): Form<AddConstraintForm>,
) -> StandardResponse {
    let ptype = ParticipantType::from_str(&participant_type)
        .ok_or_else(|| FailureResponse::NotFound(()))?;

    let tournament = Tournament::fetch(&tid, &mut *conn)?;
    tournament.check_user_is_superuser(&user.id, &mut *conn)?;
    require_resources(
        ptype,
        &tid,
        &participant_id,
        &form.category_id,
        &mut *conn,
    )?;

    let category_exists = room_categories::table
        .filter(room_categories::id.eq(&form.category_id))
        .filter(room_categories::tournament_id.eq(&tid))
        .first::<RoomCategory>(&mut *conn)
        .optional()
        .map_err(FailureResponse::from)?
        .is_some();
    if !category_exists {
        return Err(FailureResponse::NotFound(()));
    }

    conn.transaction(|conn| {
        match ptype {
            ParticipantType::Speaker => {
                let participant_exists = speakers::table
                    .filter(speakers::id.eq(&participant_id))
                    .filter(speakers::tournament_id.eq(&tid))
                    .first::<Speaker>(conn)
                    .optional()?
                    .is_some();
                if !participant_exists {
                    return Err(diesel::result::Error::NotFound);
                }

                let exists = speaker_room_constraints::table
                    .filter(speaker_room_constraints::tournament_id.eq(&tid))
                    .filter(
                        speaker_room_constraints::speaker_id
                            .eq(&participant_id),
                    )
                    .filter(
                        speaker_room_constraints::category_id
                            .eq(&form.category_id),
                    )
                    .first::<SpeakerRoomConstraint>(conn)
                    .optional()?;

                if exists.is_none() {
                    let max_pref = speaker_room_constraints::table
                        .filter(
                            speaker_room_constraints::tournament_id.eq(&tid),
                        )
                        .filter(
                            speaker_room_constraints::speaker_id
                                .eq(&participant_id),
                        )
                        .select(diesel::dsl::max(
                            speaker_room_constraints::pref,
                        ))
                        .first::<Option<i64>>(conn)?
                        .unwrap_or(0);

                    let constraint = SpeakerRoomConstraint {
                        id: uuid::Uuid::new_v4().to_string(),
                        speaker_id: participant_id.clone(),
                        category_id: form.category_id.clone(),
                        pref: max_pref + 1,
                        tournament_id: tournament.id.clone(),
                    };
                    diesel::insert_into(speaker_room_constraints::table)
                        .values(&constraint)
                        .execute(conn)?;
                }
            }
            ParticipantType::Judge => {
                let participant_exists = judges::table
                    .filter(judges::id.eq(&participant_id))
                    .filter(judges::tournament_id.eq(&tid))
                    .first::<Judge>(conn)
                    .optional()?
                    .is_some();
                if !participant_exists {
                    return Err(diesel::result::Error::NotFound);
                }

                let exists = judge_room_constraints::table
                    .filter(judge_room_constraints::tournament_id.eq(&tid))
                    .filter(
                        judge_room_constraints::judge_id.eq(&participant_id),
                    )
                    .filter(
                        judge_room_constraints::category_id
                            .eq(&form.category_id),
                    )
                    .first::<JudgeRoomConstraint>(conn)
                    .optional()?;

                if exists.is_none() {
                    let max_pref = judge_room_constraints::table
                        .filter(judge_room_constraints::tournament_id.eq(&tid))
                        .filter(
                            judge_room_constraints::judge_id
                                .eq(&participant_id),
                        )
                        .select(diesel::dsl::max(judge_room_constraints::pref))
                        .first::<Option<i64>>(conn)?
                        .unwrap_or(0);

                    let constraint = JudgeRoomConstraint {
                        id: uuid::Uuid::new_v4().to_string(),
                        judge_id: participant_id.clone(),
                        category_id: form.category_id.clone(),
                        pref: max_pref + 1,
                        tournament_id: tournament.id.clone(),
                    };
                    diesel::insert_into(judge_room_constraints::table)
                        .values(&constraint)
                        .execute(conn)?;
                }
            }
        }

        Ok::<(), diesel::result::Error>(())
    })
    .map_err(FailureResponse::from)?;

    after_edit(query, format!("/tournaments/{tid}/participants"))
}

pub async fn remove_constraint(
    Path((tid, participant_type, participant_id)): Path<(
        String,
        String,
        String,
    )>,
    user: User<true>,
    mut conn: Conn<true>,
    Query(query): Query<ModalQuery>,
    Form(form): Form<RemoveConstraintForm>,
) -> StandardResponse {
    let ptype = ParticipantType::from_str(&participant_type)
        .ok_or_else(|| FailureResponse::NotFound(()))?;

    let tournament = Tournament::fetch(&tid, &mut *conn)?;
    tournament.check_user_is_superuser(&user.id, &mut *conn)?;
    let category = room_categories::table
        .find(&form.category_id)
        .filter(room_categories::tournament_id.eq(&tid))
        .select(room_categories::private_name)
        .first::<String>(&mut *conn)?;
    let (name, prefs, mut plan) = match ptype {
        ParticipantType::Speaker => {
            use speaker_room_constraints as c;
            let name = speakers::table
                .find(&participant_id)
                .filter(speakers::tournament_id.eq(&tid))
                .select(speakers::name)
                .first::<String>(&mut *conn)?;
            let prefs = c::table
                .filter(c::tournament_id.eq(&tid))
                .filter(c::speaker_id.eq(&participant_id))
                .order((c::pref, c::id))
                .load::<SpeakerRoomConstraint>(&mut *conn)?;
            let deletes = prefs
                .iter()
                .find(|p| p.category_id == form.category_id)
                .ok_or(FailureResponse::NotFound(()))?
                .collect_deletions(&mut conn)?;
            (name, json!(prefs), deletes)
        }
        ParticipantType::Judge => {
            use judge_room_constraints as c;
            let name = judges::table
                .find(&participant_id)
                .filter(judges::tournament_id.eq(&tid))
                .select(judges::name)
                .first::<String>(&mut *conn)?;
            let prefs = c::table
                .filter(c::tournament_id.eq(&tid))
                .filter(c::judge_id.eq(&participant_id))
                .order((c::pref, c::id))
                .load::<JudgeRoomConstraint>(&mut *conn)?;
            let deletes = prefs
                .iter()
                .find(|p| p.category_id == form.category_id)
                .ok_or(FailureResponse::NotFound(()))?
                .collect_deletions(&mut conn)?;
            (name, json!(prefs), deletes)
        }
    };
    plan.inputs.insert("preferences".into(), prefs);
    plan.effects.push(
        "Remove this preference and renumber the remaining preferences.".into(),
    );
    let action = format!(
        "/tournaments/{tid}/participants/{participant_type}/{participant_id}/constraints/remove"
    );
    let mut review = form.deletion.review(
        format!("Remove {category} from {name}’s room preferences"),
        action,
        format!("/tournaments/{tid}/participants"),
        query.modal,
    );
    review.fields.push(("category_id", &form.category_id));
    if let Some(response) = review.check(plan, &tournament, &user, &mut conn)? {
        return response;
    }

    conn.transaction(|conn| {
        match ptype {
            ParticipantType::Speaker => {
                let constraints = speaker_room_constraints::table
                    .filter(speaker_room_constraints::tournament_id.eq(&tid))
                    .filter(
                        speaker_room_constraints::speaker_id
                            .eq(&participant_id),
                    )
                    .order_by(speaker_room_constraints::pref.asc())
                    .load::<SpeakerRoomConstraint>(conn)?;

                for (i, constraint) in constraints.iter().enumerate() {
                    diesel::update(speaker_room_constraints::table)
                        .filter(speaker_room_constraints::id.eq(&constraint.id))
                        .set(speaker_room_constraints::pref.eq((i + 1) as i64))
                        .execute(conn)?;
                }
            }
            ParticipantType::Judge => {
                let constraints = judge_room_constraints::table
                    .filter(judge_room_constraints::tournament_id.eq(&tid))
                    .filter(
                        judge_room_constraints::judge_id.eq(&participant_id),
                    )
                    .order_by(judge_room_constraints::pref.asc())
                    .load::<JudgeRoomConstraint>(conn)?;

                for (i, constraint) in constraints.iter().enumerate() {
                    diesel::update(judge_room_constraints::table)
                        .filter(judge_room_constraints::id.eq(&constraint.id))
                        .set(judge_room_constraints::pref.eq((i + 1) as i64))
                        .execute(conn)?;
                }
            }
        }

        Ok::<(), diesel::result::Error>(())
    })
    .map_err(FailureResponse::from)?;

    after_edit(query, format!("/tournaments/{tid}/participants"))
}

fn require_resources(
    ptype: ParticipantType,
    tid: &str,
    id: &str,
    category: &str,
    conn: &mut SqliteConnection,
) -> Result<(), FailureResponse> {
    match ptype {
        ParticipantType::Speaker => {
            speakers::table
                .filter(speakers::tournament_id.eq(tid))
                .filter(speakers::id.eq(id))
                .select(speakers::id)
                .first::<String>(conn)?;
        }
        ParticipantType::Judge => {
            judges::table
                .filter(judges::tournament_id.eq(tid))
                .filter(judges::id.eq(id))
                .select(judges::id)
                .first::<String>(conn)?;
        }
    }
    room_categories::table
        .filter(room_categories::tournament_id.eq(tid))
        .filter(room_categories::id.eq(category))
        .select(room_categories::id)
        .first::<String>(conn)?;
    Ok(())
}
