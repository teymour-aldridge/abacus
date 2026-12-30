//! Code to edit the draw.

use std::{collections::HashSet, fmt::Write};

use super::clashes::{
    AllocationClashes, AllocationWarning, Relation, WarningKind,
};
use crate::tournaments::deletions::{Delete, DeletionSet, Review, Surface};

use axum::{
    Extension,
    extract::{Path, Query, WebSocketUpgrade, ws},
    response::{IntoResponse, Redirect},
};
use diesel::{connection::LoadConnection, prelude::*, sqlite::Sqlite};
use futures::{sink::SinkExt, stream::StreamExt};
use hypertext::prelude::*;
use itertools::Itertools;
use serde::Deserialize;
use tokio::{
    sync::broadcast::{Receiver, Sender},
    task::spawn_blocking,
};
use uuid::Uuid;

use crate::{
    auth::User,
    msg::{Msg, MsgContents},
    permission::{Permission, TournamentAccess},
    schema::{
        debates, judges, judges_of_debate, rooms, rounds, teams_of_debate,
    },
    state::{Conn, DbPool},
    template::Page,
    tournaments::{
        Tournament,
        manage::sidebar::SidebarWrapper,
        participants::{Judge, TournamentParticipants},
        rooms::Room,
        rounds::{
            Round, TournamentRounds,
            draws::{
                Debate, DebateRepr, DebateTeam, RoundDrawRepr, update_pullups,
            },
        },
    },
    util_resp::{
        StandardResponse, bad_request, err_not_found, see_other_ok, success,
    },
};

#[derive(Deserialize, Debug)]
pub struct EditDrawsQueryString {
    #[serde(default)]
    rounds: Vec<String>,
    selected_judge_id: Option<String>,
    source_debate_id: Option<String>,
    selected_room_id: Option<String>,
    source_room_debate_id: Option<String>,
    error: Option<String>,
    #[serde(default)]
    partial: bool,
    #[serde(default)]
    modal: bool,
}

#[tracing::instrument(skip(conn))]
pub async fn edit_draws_page(
    Path(tournament_id): Path<String>,
    axum_extra::extract::Query(query): axum_extra::extract::Query<
        EditDrawsQueryString,
    >,
    user: User<true>,
    mut conn: Conn<true>,
) -> StandardResponse {
    let tournament = Tournament::fetch(&tournament_id, &mut *conn)?;
    let access =
        TournamentAccess::resolve(&tournament_id, Some(&user.id), &mut *conn)?;
    if !can_allocate(&access) {
        return crate::util_resp::unauthorized();
    }

    if query.rounds.is_empty() {
        return err_not_found();
    }
    let rounds_vec = query.rounds;

    let _all_rounds =
        TournamentRounds::fetch(&tournament.id, &mut *conn).unwrap();

    let draw = match load_draw_allocator_context(
        &tournament.id,
        &rounds_vec,
        &mut *conn,
    ) {
        Some(draw) if draw.rounds.len() == rounds_vec.len() => draw,
        Some(_) | None => {
            return err_not_found();
        }
    };
    let DrawAllocatorContext {
        rounds: rounds2edit,
        round_ids,
        reprs: draw_reprs,
        participants,
        unallocated_rooms,
        clashes,
    } = draw;

    let current_rounds = crate::tournaments::rounds::Round::current_rounds(
        &tournament.id,
        &mut *conn,
    );

    if query.partial || query.modal {
        let state = DrawAllocatorState::from_query(
            &participants,
            &unallocated_rooms,
            &draw_reprs,
            query
                .selected_judge_id
                .as_deref()
                .filter(|_| access.allows(Permission::ManageJudgeAlloc)),
            query.source_debate_id.as_deref(),
            query
                .selected_room_id
                .as_deref()
                .filter(|_| access.allows(Permission::ManageRoomAlloc)),
            query.source_room_debate_id.as_deref(),
        );

        let content = DrawAllocatorPage {
            access: &access,
            clashes: &clashes,
            tournament: &tournament,
            reprs: &draw_reprs,
            participants: &participants,
            unallocated_rooms: &unallocated_rooms,
            round_ids: &round_ids,
            state,
            error: query.error.as_deref(),
            oob: false,
        };
        if query.modal {
            let return_url = format!(
                "/tournaments/{}/rounds/{}/draw",
                tournament.id, rounds2edit[0].seq
            );
            return success(
                crate::ui::presentation::modal(
                    "Allocate draw",
                    &return_url,
                    content,
                )
                .render(),
            );
        }
        return success(content.render());
    }

    success(
        Page::new()
            .tournament(tournament.clone())
            .user(user)
            .current_rounds(current_rounds)
            .active_nav(crate::template::ActiveNav::Draw)

            .body(maud! {
                SidebarWrapper rounds=(&_all_rounds) tournament=(&tournament) active_page=(Some(crate::tournaments::manage::sidebar::SidebarPage::Draw)) selected_seq=(Some(rounds2edit[0].seq)) {
                    (DrawAllocatorPage {
                        access: &access,
                        clashes: &clashes,
                        tournament: &tournament,
                        reprs: &draw_reprs,
                        participants: &participants,
                        unallocated_rooms: &unallocated_rooms,
                        round_ids: &round_ids,
                        state: DrawAllocatorState::from_query(
                            &participants,
                            &unallocated_rooms,
                            &draw_reprs,
                            query.selected_judge_id.as_deref().filter(|_| access.allows(Permission::ManageJudgeAlloc)),
                            query.source_debate_id.as_deref(),
                            query.selected_room_id.as_deref().filter(|_| access.allows(Permission::ManageRoomAlloc)),
                            query.source_room_debate_id.as_deref(),
                        ),
                        error: query.error.as_deref(),
                        oob: false,
                    })
                }
            })
            .render(),
    )
}

fn can_allocate(access: &TournamentAccess) -> bool {
    access.allows(Permission::ManageJudgeAlloc)
        || access.allows(Permission::ManageRoomAlloc)
}

struct DrawAllocatorPage<'a> {
    access: &'a TournamentAccess,
    clashes: &'a AllocationClashes,
    tournament: &'a Tournament,
    reprs: &'a [RoundDrawRepr],
    participants: &'a TournamentParticipants,
    unallocated_rooms: &'a [Room],
    round_ids: &'a [String],
    state: DrawAllocatorState<'a>,
    error: Option<&'a str>,
    oob: bool,
}

struct DrawAllocatorContext {
    rounds: Vec<Round>,
    round_ids: Vec<String>,
    reprs: Vec<RoundDrawRepr>,
    participants: TournamentParticipants,
    unallocated_rooms: Vec<Room>,
    clashes: AllocationClashes,
}

#[derive(Clone)]
enum DrawAllocatorState<'a> {
    Allocation,
    JudgeSelected(SelectedJudge<'a>),
    RoomSelected(SelectedRoom<'a>),
}

#[derive(Clone)]
struct SelectedJudge<'a> {
    judge: &'a Judge,
    source: DrawLocOcc<'a>,
}

#[derive(Clone)]
struct SelectedRoom<'a> {
    room_id: &'a str,
    location: DrawLocation<'a>,
}

#[derive(Clone, Copy)]
enum DrawLocation<'a> {
    Unallocated,
    Debate(&'a str),
}

#[derive(Clone)]
struct DrawLocOcc<'a> {
    location: DrawLocation<'a>,
    panel_snapshot: String,
}

impl DrawLocation<'_> {
    fn debate_id(&self) -> Option<&str> {
        match self {
            DrawLocation::Unallocated => None,
            DrawLocation::Debate(debate_id) => Some(debate_id),
        }
    }
}

impl<'a> DrawAllocatorState<'a> {
    fn from_query(
        participants: &'a TournamentParticipants,
        unallocated_rooms: &'a [Room],
        reprs: &'a [RoundDrawRepr],
        selected_judge_id: Option<&'a str>,
        source_debate_id: Option<&'a str>,
        selected_room_id: Option<&'a str>,
        _source_room_debate_id: Option<&'a str>,
    ) -> Self {
        if let Some(judge) =
            selected_judge_id.and_then(|id| participants.judges.get(id))
        {
            let location = match source_debate_id {
                Some(debate_id)
                    if reprs
                        .iter()
                        .flat_map(|repr| &repr.debates)
                        .any(|debate| debate.debate.id == debate_id) =>
                {
                    DrawLocation::Debate(debate_id)
                }
                Some(_) => return Self::Allocation,
                None => DrawLocation::Unallocated,
            };

            let Some(source) = draw_loc_occ_from_repr(reprs, location) else {
                return Self::Allocation;
            };

            return Self::JudgeSelected(SelectedJudge { judge, source });
        }

        if let Some(room_id) = selected_room_id {
            if let Some((room_id, location)) =
                selected_room_from_repr(unallocated_rooms, reprs, room_id)
            {
                return Self::RoomSelected(SelectedRoom { room_id, location });
            }
        }

        Self::Allocation
    }

    fn selected_judge(&self) -> Option<&'a Judge> {
        match self {
            Self::Allocation => None,
            Self::JudgeSelected(source) => Some(source.judge),
            Self::RoomSelected(_) => None,
        }
    }

    fn selected_judge_is(&self, judge_id: &str) -> bool {
        self.selected_judge()
            .is_some_and(|judge| judge.id == judge_id)
    }

    fn selected_room_is(&self, room_id: &str) -> bool {
        match self {
            Self::RoomSelected(source) => source.room_id == room_id,
            Self::Allocation | Self::JudgeSelected(_) => false,
        }
    }
}

impl Renderable for DrawAllocatorPage<'_> {
    fn render_to(
        &self,
        buffer: &mut hypertext::Buffer<hypertext::context::Node>,
    ) {
        let edit_url = edit_path(self.tournament, self.round_ids);
        let ws_url = format!(
            "/tournaments/{}/rounds/draws/edit/ws?rounds={}",
            self.tournament.id,
            self.round_ids.join(",")
        );
        // Conflict data must not leak through colour, counts, titles or the key.
        let selected_judge = self
            .state
            .selected_judge()
            .filter(|_| self.access.allows(Permission::ViewConflicts));
        let earliest_seq = self
            .reprs
            .iter()
            .map(|repr| repr.round.seq)
            .min()
            .unwrap_or(0);
        let selection = match &self.state {
            DrawAllocatorState::Allocation => None,
            DrawAllocatorState::JudgeSelected(source) => {
                Some(("Selected judge", source.judge.name.as_str()))
            }
            DrawAllocatorState::RoomSelected(source) => self
                .unallocated_rooms
                .iter()
                .find(|room| room.id == source.room_id)
                .map(|room| room.name.as_str())
                .or_else(|| {
                    self.reprs
                        .iter()
                        .flat_map(|repr| &repr.debates)
                        .find(|debate| {
                            debate.debate.room_id.as_deref()
                                == Some(source.room_id)
                        })
                        .and_then(|debate| debate.room.as_ref())
                        .map(|room| room.name.as_str())
                })
                .map(|name| ("Selected room", name)),
        };
        maud! {
            div id="draw-allocator" class="draw-allocator"
                hx-ext="ws" hx-swap-oob="outerHTML"[self.oob] "ws-connect"=(ws_url) {
                div class="draw-allocator-header" {
                    h1 { "Draw editor" }
                }

                div class="draw-allocator-tools" {
                    @if let Some((kind, name)) = selection {
                        div class="draw-selection-context" role="group" aria-label="Current allocation selection" {
                            div class="draw-selection-identity" {
                                span class="draw-selection-label" { (kind) }
                                span class="draw-selected-name" { (name) }
                            }
                            span class="draw-selection-instruction" { "Choose a destination" }
                            a class="draw-clear-selection" href=(edit_url)
                                hx-get=(partial_href(&edit_url))
                                hx-target="#draw-allocator"
                                hx-swap="outerHTML show:none"
                                hx-push-url="false" { "Clear selection" }
                        }
                    } @else {
                        span class="draw-allocation-hint" { "Select a room or judge to allocate" }
                    }
                    @if self.access.allows(Permission::ViewConflicts) {
                        details class="draw-clash-help" {
                            summary { "About allocation warnings" }
                            p {
                                "Warnings are advisory, not blocking. "
                                span class="draw-kind-personal" { "Personal" } ": declared clashes. "
                                span class="draw-kind-institutional" { "Institutional" } ": shared affiliation. "
                                span class="draw-kind-history" { "History" } ": earlier debate encounters (including trainees)."
                            }
                            p { "History counts times judging a team or sharing a panel with a judge, before the displayed round. Unallocated judges use the earliest displayed round. Zero counts are omitted." }
                        }
                    }
                    @if self.access.is_superuser() {
                        details class="draw-team-swap" {
                            summary { "Swap teams" }
                            form method="post" action=(format!("/tournaments/{}/rounds/draws/edit/move_team",self.tournament.id))
                                hx-post=(format!("/tournaments/{}/rounds/draws/edit/move_team?partial=true",self.tournament.id)) hx-target="#draw-allocator" hx-swap="outerHTML" {
                                @for id in self.round_ids { input type="hidden" name="rounds" value=(id); }
                                @for (field,label) in [("team1_id","First team"),("team2_id","Second team")] {
                                    label class="form-label" { (label)
                                        select class="form-select" name=(field) required {
                                            @for repr in self.reprs { @for debate in &repr.debates { @for assigned in &debate.teams_of_debate {
                                                @if let Some(team)=debate.teams.get(&assigned.team_id) { option value=(team.id) { (self.participants.canonical_name_of_team(team)) } }
                                            } } }
                                        }
                                    }
                                }
                                button type="submit" class="btn btn-primary" { "Swap teams" }
                            }
                        }
                    }

                }

                @if selected_judge.is_some() {
                    div class="draw-relation-key" aria-label="Links to the selected judge" {
                        span { span class="draw-kind-personal" { "Personal" span class="draw-clash-tag" { "clash (p)" } } span class="draw-meta" { " — declared clash" } }
                        span { span class="draw-kind-institutional" { "Institutional" span class="draw-clash-tag" { "clash (i)" } } span class="draw-meta" { " — shared institution" } }
                        span { span class="draw-kind-history" { "History" span class="draw-encounter-count" title="Number of earlier debate encounters" { "n prior" } } span class="draw-meta" { " — earlier debates" } }
                    }
                }

                @if let Some(error) = draw_error_message(self.error) {
                    div class="alert alert-danger" role="alert" { (error) }
                }

                div class="draw-unallocated-pools" {
                    @if self.access.allows(Permission::ManageRoomAlloc) {
                    section class="draw-unallocated-bar draw-unallocated-rooms" {
                        h2 { "Unallocated rooms" }
                        div class="draw-judge-strip" {
                            @for room in self.unallocated_rooms {
                                @let href = select_room_href(self.tournament, self.round_ids, &room.id, None);
                                a class=(room_link_class(&self.state, &room.id, "judge-pill room-pill"))
                                    href=(&href)
                                    hx-get=(partial_href(&href))
                                    hx-target="#draw-allocator"
                                    hx-swap="outerHTML show:none"
                                    hx-push-url="false" {
                                    (room.name)
                                }
                            }
                            @if self.unallocated_rooms.is_empty() {
                                span class="draw-empty-slot" { "No unallocated rooms" }
                            }
                            @if let DrawAllocatorState::RoomSelected(source) = &self.state {
                                span class="draw-inline-action" {
                                    (MoveRoomActionForm {
                                        tournament: self.tournament,
                                        round_ids: self.round_ids,
                                        room_id: source.room_id,
                                        source_debate_id: source.location.debate_id(),
                                        target_debate_id: None,
                                        label: "De-allocate".to_string(),
                                        disabled: matches!(source.location, DrawLocation::Unallocated),
                                    })
                                }
                            }
                        }
                    }

                    }
                    @if self.access.allows(Permission::ManageJudgeAlloc) {
                    section class="draw-unallocated-bar draw-unallocated-judges" {
                        h2 { "Unallocated judges" }
                        div class="draw-judge-strip" {
                            @let allocated_judge_ids = allocated_judge_ids(self.reprs);
                            @for judge in self.participants.judges.values().filter(|judge| !allocated_judge_ids.contains(&judge.id)) {
                                @let href = select_judge_href(self.tournament, self.round_ids, &judge.id, None);
                                @let relation = selected_judge.map(|source| self.clashes.judge_relation(self.participants, source, judge, earliest_seq)).unwrap_or_default();
                                a class=(judge_link_class(&self.state, &judge.id, &format!("judge-pill {}", render::relation_class(relation))))
                                    href=(&href)
                                    hx-get=(partial_href(&href))
                                    hx-target="#draw-allocator"
                                    hx-swap="outerHTML show:none"
                                    hx-push-url="false" {
                                    span {
                                        span class="draw-judge-identity" { (judge.name) " " span class="draw-judge-number" { "(j" (judge.number) ")" } }
                                        (render::relation_marks(relation, false))
                                        @if self.state.selected_judge_is(&judge.id) {
                                            " " span class="draw-selected-marker" { "Selected" }
                                        }
                                    }
                                }
                            }
                            @if let DrawAllocatorState::JudgeSelected(source) = &self.state {
                                span class="draw-inline-action" {
                                    (MoveJudgeHtmlForm {
                                        tournament: self.tournament,
                                        judge: source.judge,
                                        source: source.source.clone(),
                                        dest: MoveJudgeDestination {
                                            target: DrawLocOcc {
                                                location: DrawLocation::Unallocated,
                                                panel_snapshot: unallocated_snapshot(),
                                            },
                                            role: Role::Panelist,
                                        },
                                        label: "Move here".to_string(),
                                        disabled: matches!(source.source.location, DrawLocation::Unallocated),
                                    })
                                }
                            }
                        }
                    }

                    }
                }
                @for repr in self.reprs {
                    @let relations = selected_judge.map(|judge| (self.clashes, judge, repr.round.seq));
                    section class="draw-round-section" {
                        h2 { (repr.round.name) }
                        table class="table draw-table" {
                            thead {
                                tr {
                                    th scope="col" { "#" }
                                    th scope="col" { "Room" }
                                    @for i in 0..self.tournament.teams_per_side {
                                        @for side in 0..2 {
                                            th scope="col" {
                                                (crate::tournaments::rounds::side_names::name_of_side(self.tournament, side, i, true))
                                            }
                                        }
                                    }
                                    th scope="col" {
                                        "Judges"
                                        div class="draw-panel-grid draw-panel-head" {
                                            span { "Chair" }
                                            span { "Panelist" }
                                            span { "Trainee" }
                                        }
                                    }
                                }
                            }
                            tbody {
                                @for debate in &repr.debates {
                                    tr {
                                        th scope="row" { (debate.debate.number) }
                                        td class="draw-room-cell" data-label="Room" {
                                            (render::room_cell(self.tournament, self.round_ids, debate, &self.state, self.access.allows(Permission::ManageRoomAlloc)))
                                        }
                                        @for debate_team in &debate.teams_of_debate {
                                            td class="draw-team-cell" data-label=(crate::tournaments::rounds::side_names::name_of_side(self.tournament, debate_team.side, debate_team.seq, true)) {
                                                @let team = self.participants.teams.get(&debate_team.team_id).unwrap();
                                                @let relation = selected_judge.map(|source| self.clashes.team_relation(self.participants, source, team, repr.round.seq)).unwrap_or_default();
                                                a class=(render::relation_class(relation)) href=(format!("/tournaments/{}/teams/{}", self.tournament.id, debate_team.team_id)) {
                                                    (self.participants.canonical_name_of_team(team))
                                                    (render::relation_marks(relation, true))
                                                }
                                            }
                                        }
                                        td class="draw-panel-cell" data-label="Judges" {
                                            div class="draw-panel-grid" {
                                            (render::judge_role(self.tournament, self.round_ids, self.participants, debate, &self.state, Role::Chair, "Chair", self.access.allows(Permission::ManageJudgeAlloc), relations))
                                            (render::judge_role(self.tournament, self.round_ids, self.participants, debate, &self.state, Role::Panelist, "Panelist", self.access.allows(Permission::ManageJudgeAlloc), relations))
                                            (render::judge_role(self.tournament, self.round_ids, self.participants, debate, &self.state, Role::Trainee, "Trainee", self.access.allows(Permission::ManageJudgeAlloc), relations))
                                            }
                                            @if self.access.allows(Permission::ViewConflicts) {
                                                @if let Some(judge) = self.state.selected_judge() {
                                                    @if !debate.judges_of_debate.iter().any(|assigned| assigned.judge_id == judge.id) {
                                                        (render::clash_warnings(
                                                            &format!("If allocating {} here", judge.name),
                                                            self.clashes.warnings(self.participants, debate, judge, repr.round.seq),
                                                            true,
                                                        ))
                                                    }
                                                }
                                                @for assigned in &debate.judges_of_debate {
                                                    @if let Some(judge) = self.participants.judges.get(&assigned.judge_id) {
                                                        (render::clash_warnings(
                                                            &judge.name,
                                                            self.clashes.warnings(self.participants, debate, judge, repr.round.seq),
                                                            false,
                                                        ))
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

            }
        }
        .render_to(buffer);
    }
}

mod render {
    use super::*;

    fn kind_class(kind: WarningKind) -> &'static str {
        match kind {
            WarningKind::Personal => "draw-kind-personal",
            WarningKind::Institutional => "draw-kind-institutional",
            WarningKind::History => "draw-kind-history",
        }
    }

    pub(super) fn relation_class(relation: Relation) -> &'static str {
        if relation.is_empty() {
            ""
        } else if relation.personal {
            kind_class(WarningKind::Personal)
        } else if relation.institutional {
            kind_class(WarningKind::Institutional)
        } else {
            kind_class(WarningKind::History)
        }
    }

    pub(super) fn relation_marks(
        relation: Relation,
        team: bool,
    ) -> impl Renderable {
        let plural = if relation.encounters == 1 { "" } else { "s" };
        let history = if team {
            format!(
                "Judged by the selected judge in {} earlier debate{plural}",
                relation.encounters
            )
        } else {
            format!(
                "Shared a panel with the selected judge in {} earlier debate{plural}",
                relation.encounters
            )
        };
        maud! {
            @if !relation.is_empty() {
                " " span class="draw-relation-metadata" {
                    @if relation.personal {
                        span class="draw-relation-mark draw-clash-tag draw-kind-personal" title="Declared personal clash with the selected judge" {
                            span aria-hidden="true" { "clash (p)" }
                            span class="visually-hidden" { "Personal clash with the selected judge" }
                        }
                    }
                    @if relation.institutional {
                        span class="draw-relation-mark draw-clash-tag draw-kind-institutional" title="Shares an institution with the selected judge" {
                            span aria-hidden="true" { "clash (i)" }
                            span class="visually-hidden" { "Institutional clash with the selected judge" }
                        }
                    }
                    @if relation.encounters > 0 {
                        span class="draw-relation-mark draw-encounter-count draw-kind-history" title=(&history) {
                            span aria-hidden="true" { (relation.encounters) " prior" }
                            span class="visually-hidden" { (history) }
                        }
                    }
                }
            }
        }
    }

    pub(super) fn clash_warnings(
        label: &str,
        warnings: Vec<AllocationWarning>,
        preview: bool,
    ) -> impl Renderable + '_ {
        maud! {
            @if !warnings.is_empty() {
                details class=(if preview { "draw-clash-warning draw-clash-preview" } else { "draw-clash-warning" }) open[preview] {
                    summary {
                        span class="draw-warning-count" { (warnings.len()) " warning" @if warnings.len() != 1 { "s" } }
                        span class="draw-warning-context" { " · " (label) }
                    }
                    ul {
                        @for warning in &warnings {
                            li { span class=(kind_class(warning.kind)) { (warning.kind.label()) } ": " (warning.message) }
                        }
                    }
                }
            }
        }
    }

    pub(super) fn room_cell<'a>(
        tournament: &'a Tournament,
        round_ids: &'a [String],
        debate: &'a DebateRepr,
        state: &'a DrawAllocatorState<'a>,
        allowed: bool,
    ) -> impl Renderable + 'a {
        let selected_already_in_target = match state {
            DrawAllocatorState::RoomSelected(source) => {
                source.location.debate_id() == Some(debate.debate.id.as_str())
            }
            DrawAllocatorState::Allocation
            | DrawAllocatorState::JudgeSelected(_) => false,
        };

        maud! {
            div class="draw-room-slot" {
                @if let (Some(room), Some(room_id)) = (&debate.room, debate.debate.room_id.as_deref()) {
                    @let href = select_room_href(tournament, round_ids, room_id, Some(&debate.debate.id));
                    @if allowed {
                    a class=(room_link_class(state, room_id, "judge-pill room-pill"))
                        href=(&href)
                        hx-get=(partial_href(&href))
                        hx-target="#draw-allocator"
                        hx-swap="outerHTML show:none"
                        hx-push-url="false" {
                        (room.name)
                    }
                    } @else { span { (room.name) } }
                } @else {
                    @if !(allowed && matches!(state, DrawAllocatorState::RoomSelected(_))) {
                        span class="draw-empty-slot" { "Open" }
                    }
                }
                @if let (true, DrawAllocatorState::RoomSelected(source)) = (allowed, state) {
                    div class="draw-cell-action" {
                        (MoveRoomActionForm {
                            tournament,
                            round_ids,
                            room_id: source.room_id,
                            source_debate_id: source.location.debate_id(),
                            target_debate_id: Some(&debate.debate.id),
                            label: if debate.room.is_some() {
                                "Swap here".to_string()
                            } else {
                                "Move here".to_string()
                            },
                            disabled: selected_already_in_target,
                        })
                    }
                }
            }
        }
    }

    pub(super) fn judge_role<'a>(
        tournament: &'a Tournament,
        round_ids: &'a [String],
        participants: &'a TournamentParticipants,
        debate: &'a DebateRepr,
        state: &'a DrawAllocatorState<'a>,
        role: Role,
        role_label: &'a str,
        allowed: bool,
        relations: Option<(&'a AllocationClashes, &'a Judge, i64)>,
    ) -> impl Renderable + 'a {
        let status = role.to_string();
        let judges = debate
            .judges_of_debate
            .iter()
            .filter(|dj| dj.status == status)
            .collect_vec();
        let panel_snapshot = panel_snapshot_for_debate(debate);
        let selected_already_in_target_role = match state {
            DrawAllocatorState::Allocation => false,
            DrawAllocatorState::JudgeSelected(source) => {
                source.source.location.debate_id()
                    == Some(debate.debate.id.as_str())
                    && judges.iter().any(|dj| dj.judge_id == source.judge.id)
            }
            DrawAllocatorState::RoomSelected(_) => false,
        };

        maud! {
            div class=(format!("draw-role-column draw-role-{}", role.to_string().to_lowercase())) data-role-label=(role_label) role="group" aria-label=(role_label) {
                div class="draw-role-judges" {
                    @for debate_judge in &judges {
                        @let judge = participants.judges.get(&debate_judge.judge_id).unwrap();
                        @let href = select_judge_href(tournament, round_ids, &judge.id, Some(&debate.debate.id));
                        @let relation = relations.map(|(clashes, source, seq)| clashes.judge_relation(participants, source, judge, seq)).unwrap_or_default();
                        @if allowed {
                        a class=(judge_link_class(state, &judge.id, &format!("judge-pill {}", relation_class(relation))))
                            href=(&href)
                            hx-get=(partial_href(&href))
                            hx-target="#draw-allocator"
                            hx-swap="outerHTML show:none"
                            hx-push-url="false" {
                            span {
                                span class="draw-judge-identity" { (judge.name) " " span class="draw-judge-number" { "(j" (judge.number) ")" } }
                                (relation_marks(relation, false))
                                @if state.selected_judge_is(&judge.id) {
                                    " " span class="draw-selected-marker" { "Selected" }
                                }
                            }
                        }
                        } @else { span class=(relation_class(relation)) { (judge.name) (relation_marks(relation, false)) } }
                    }
                    @let show_open_slot = judges.is_empty() || role != Role::Chair;
                    @if judges.is_empty() && !(allowed && matches!(state, DrawAllocatorState::JudgeSelected(_))) {
                        span class="draw-empty-slot" { "Unassigned" }
                    }
                    @if let (true, DrawAllocatorState::JudgeSelected(source)) = (allowed, state) {
                        @if show_open_slot || role == Role::Chair {
                            div class="draw-cell-action" {
                                (MoveJudgeHtmlForm {
                                    tournament,
                                    judge: source.judge,
                                    source: source.source.clone(),
                                    dest: MoveJudgeDestination {
                                        target: DrawLocOcc {
                                            location: DrawLocation::Debate(
                                                &debate.debate.id,
                                            ),
                                            panel_snapshot: panel_snapshot.clone(),
                                        },
                                        role,
                                    },
                                    label: match role {
                                        Role::Chair if !judges.is_empty() => "Replace chair",
                                        Role::Chair => "Assign chair",
                                        Role::Panelist => "Add to panel",
                                        Role::Trainee => "Add trainee",
                                    }.to_string(),
                                    disabled: selected_already_in_target_role,
                                })
                            }
                        }
                    }
                }
            }
        }
    }
}

fn allocated_judge_ids(reprs: &[RoundDrawRepr]) -> HashSet<String> {
    reprs
        .iter()
        .flat_map(|repr| {
            repr.debates.iter().flat_map(|debate| {
                debate
                    .judges_of_debate
                    .iter()
                    .map(|debate_judge| debate_judge.judge_id.clone())
            })
        })
        .collect()
}

fn allocated_room_ids(reprs: &[RoundDrawRepr]) -> HashSet<String> {
    reprs
        .iter()
        .flat_map(|repr| {
            repr.debates
                .iter()
                .filter_map(|debate| debate.debate.room_id.clone())
        })
        .collect()
}

fn unallocated_rooms_for_repr(
    tournament_id: &str,
    reprs: &[RoundDrawRepr],
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> Vec<Room> {
    let allocated_room_ids = allocated_room_ids(reprs);
    rooms::table
        .filter(rooms::tournament_id.eq(tournament_id))
        .order_by(rooms::priority.asc())
        .load::<Room>(conn)
        .unwrap()
        .into_iter()
        .filter(|room| !allocated_room_ids.contains(&room.id))
        .collect()
}

fn selected_room_from_repr<'a>(
    unallocated_rooms: &'a [Room],
    reprs: &'a [RoundDrawRepr],
    room_id: &str,
) -> Option<(&'a str, DrawLocation<'a>)> {
    if let Some(room) = unallocated_rooms.iter().find(|room| room.id == room_id)
    {
        return Some((&room.id, DrawLocation::Unallocated));
    }

    reprs
        .iter()
        .flat_map(|repr| &repr.debates)
        .find_map(|debate| {
            debate.room.as_ref()?;
            let debate_room_id = debate.debate.room_id.as_deref()?;
            if debate_room_id == room_id {
                Some((debate_room_id, DrawLocation::Debate(&debate.debate.id)))
            } else {
                None
            }
        })
}

fn load_draw_allocator_context(
    tournament_id: &str,
    requested_round_ids: &[String],
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> Option<DrawAllocatorContext> {
    let rounds2edit = rounds::table
        .filter(rounds::id.eq_any(requested_round_ids))
        .filter(rounds::tournament_id.eq(tournament_id))
        .load::<Round>(conn)
        .optional()
        .unwrap()?;

    let round_ids =
        rounds2edit.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
    let reprs = rounds2edit
        .iter()
        .cloned()
        .map(|round| RoundDrawRepr::of_round(round, conn))
        .collect::<Vec<_>>();
    let participants = TournamentParticipants::load(tournament_id, conn);
    let unallocated_rooms =
        unallocated_rooms_for_repr(tournament_id, &reprs, conn);

    Some(DrawAllocatorContext {
        rounds: rounds2edit,
        round_ids,
        reprs,
        participants,
        unallocated_rooms,
        clashes: AllocationClashes::load(tournament_id, conn),
    })
}

fn validate_round_ids(
    tournament_id: &str,
    ids: &[String],
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> Result<(), crate::util_resp::FailureResponse> {
    let count = rounds::table
        .filter(rounds::tournament_id.eq(tournament_id))
        .filter(rounds::id.eq_any(ids))
        .count()
        .get_result::<i64>(conn)?;
    if ids.is_empty() || count as usize != ids.len() {
        return Err(crate::util_resp::FailureResponse::NotFound(()));
    }
    Ok(())
}

pub(in crate::tournaments) fn edit_path(
    tournament: &Tournament,
    round_ids: &[String],
) -> String {
    edit_path_for_tournament_id(&tournament.id, round_ids)
}

fn edit_path_for_tournament_id(
    tournament_id: &str,
    round_ids: &[String],
) -> String {
    format!(
        "/tournaments/{tournament_id}/rounds/draws/edit?{}",
        rounds_query(round_ids)
    )
}

fn edit_path_with_error(
    tournament_id: &str,
    round_ids: &[String],
    error: &str,
) -> String {
    format!(
        "{}&error={error}",
        edit_path_for_tournament_id(tournament_id, round_ids)
    )
}

fn rounds_query(round_ids: &[String]) -> String {
    round_ids
        .iter()
        .map(|round_id| format!("rounds={round_id}"))
        .join("&")
}

fn partial_href(href: &str) -> String {
    if href.contains('?') {
        format!("{href}&partial=true")
    } else {
        format!("{href}?partial=true")
    }
}

fn select_judge_href(
    tournament: &Tournament,
    round_ids: &[String],
    judge_id: &str,
    source_debate_id: Option<&str>,
) -> String {
    let mut href = format!(
        "{}&selected_judge_id={judge_id}",
        edit_path(tournament, round_ids)
    );
    if let Some(source_debate_id) = source_debate_id {
        write!(href, "&source_debate_id={source_debate_id}").unwrap();
    }
    href
}

fn select_room_href(
    tournament: &Tournament,
    round_ids: &[String],
    room_id: &str,
    source_debate_id: Option<&str>,
) -> String {
    let mut href = format!(
        "{}&selected_room_id={room_id}",
        edit_path(tournament, round_ids)
    );
    if let Some(source_debate_id) = source_debate_id {
        write!(href, "&source_room_debate_id={source_debate_id}").unwrap();
    }
    href
}

fn judge_link_class(
    state: &DrawAllocatorState<'_>,
    judge_id: &str,
    base_class: &str,
) -> String {
    if state.selected_judge_is(judge_id) {
        format!("{base_class} selected")
    } else {
        base_class.to_string()
    }
}

fn room_link_class(
    state: &DrawAllocatorState<'_>,
    room_id: &str,
    base_class: &str,
) -> String {
    if state.selected_room_is(room_id) {
        format!("{base_class} selected")
    } else {
        base_class.to_string()
    }
}

fn panel_snapshot_for_debate(debate: &DebateRepr) -> String {
    let rows = debate
        .judges_of_debate
        .iter()
        .map(|dj| (dj.judge_id.clone(), dj.status.clone()))
        .collect_vec();
    panel_snapshot("debate", Some(&debate.debate.id), rows)
}

fn unallocated_snapshot() -> String {
    "unallocated".to_owned()
}

fn draw_loc_occ_from_repr<'a>(
    reprs: &'a [RoundDrawRepr],
    location: DrawLocation<'a>,
) -> Option<DrawLocOcc<'a>> {
    let panel_snapshot = match location {
        DrawLocation::Debate(debate_id) => reprs
            .iter()
            .flat_map(|repr| &repr.debates)
            .find(|debate| debate.debate.id == debate_id)
            .map(panel_snapshot_for_debate)?,
        DrawLocation::Unallocated => unallocated_snapshot(),
    };

    Some(DrawLocOcc {
        location,
        panel_snapshot,
    })
}

fn panel_snapshot(
    kind: &str,
    debate_id: Option<&str>,
    mut rows: Vec<(String, String)>,
) -> String {
    rows.sort_unstable();
    let mut canonical = String::new();
    canonical.push_str(kind);
    if let Some(debate_id) = debate_id {
        canonical.push(':');
        canonical.push_str(debate_id);
    }
    for (judge_id, status) in rows {
        canonical.push('|');
        canonical.push_str(&judge_id);
        canonical.push(':');
        canonical.push_str(&status);
    }
    canonical
}

/// Computes a key used for optimistic concurrency control on the source and
/// destination panels. Where another request modified either panel since the
/// button was rendered, we abort the request and require the user to retry it.
fn panel_change_key(from_panel: &str, to_panel: &str) -> String {
    use std::hash::Hasher as _;

    let mut canonical = String::new();
    canonical.push_str("from:");
    canonical.push_str(from_panel);
    canonical.push_str("|");
    canonical.push_str("to:");
    canonical.push_str(to_panel);

    let mut hasher = fnv::FnvHasher::default();
    hasher.write(canonical.as_bytes());
    format!("{:016x}", hasher.finish())
}

fn panel_snapshot_for_debate_id(
    debate_id: &str,
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> Result<String, diesel::result::Error> {
    let rows = judges_of_debate::table
        .filter(judges_of_debate::debate_id.eq(debate_id))
        .select((judges_of_debate::judge_id, judges_of_debate::status))
        .load::<(String, String)>(conn)?;
    Ok(panel_snapshot("debate", Some(debate_id), rows))
}

fn debate_round_seq(
    debate_id: &str,
    tournament_id: &str,
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> Result<i64, diesel::result::Error> {
    debates::table
        .inner_join(rounds::table.on(rounds::id.eq(debates::round_id)))
        .filter(debates::id.eq(debate_id))
        .filter(debates::tournament_id.eq(tournament_id))
        .select(rounds::seq)
        .first::<i64>(conn)
}

fn round_ids_for_seq(
    tournament_id: &str,
    round_seq: i64,
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> Result<Vec<String>, diesel::result::Error> {
    rounds::table
        .filter(rounds::tournament_id.eq(tournament_id))
        .filter(rounds::seq.eq(round_seq))
        .select(rounds::id)
        .load::<String>(conn)
}

fn current_debate_for_judge_in_seq(
    judge_id: &str,
    tournament_id: &str,
    round_seq: i64,
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> Result<Option<String>, diesel::result::Error> {
    judges_of_debate::table
        .inner_join(
            debates::table.on(debates::id.eq(judges_of_debate::debate_id)),
        )
        .inner_join(rounds::table.on(rounds::id.eq(debates::round_id)))
        .filter(judges_of_debate::judge_id.eq(judge_id))
        .filter(rounds::tournament_id.eq(tournament_id))
        .filter(rounds::seq.eq(round_seq))
        .select(judges_of_debate::debate_id)
        .first::<String>(conn)
        .optional()
}

fn draw_error_message(code: Option<&str>) -> Option<&'static str> {
    match code {
        Some("conflict") => Some("That panel was modified, please try again."),
        _ => None,
    }
}

struct MoveJudgeHtmlForm<'a> {
    tournament: &'a Tournament,
    judge: &'a Judge,
    source: DrawLocOcc<'a>,
    dest: MoveJudgeDestination<'a>,
    label: String,
    disabled: bool,
}

struct MoveJudgeDestination<'a> {
    target: DrawLocOcc<'a>,
    role: Role,
}

impl Renderable for MoveJudgeHtmlForm<'_> {
    fn render_to(
        &self,
        buffer: &mut hypertext::Buffer<hypertext::context::Node>,
    ) {
        maud! {
            form class="draw-move-form" method="post" action=(format!("/tournaments/{}/rounds/draws/edit/move", self.tournament.id)) hx-post=(format!("/tournaments/{}/rounds/draws/edit/move?partial=true", self.tournament.id))
                hx-target="#draw-allocator" hx-swap="outerHTML" {
                input type="hidden" name="judge_id" value=(self.judge.id);
                input type="hidden" name="to_debate_id" value=(self.dest.target.location.debate_id().unwrap_or(""));
                input type="hidden" name="role" value=(self.dest.role.to_string());
                input type="hidden" name="from_debate_id" value=(self.source.location.debate_id().unwrap_or(""));
                input type="hidden" name="change_key" value=(panel_change_key(&self.source.panel_snapshot, &self.dest.target.panel_snapshot));
                button class="btn btn-outline-secondary btn-sm" type="submit" disabled[self.disabled] {
                    (self.label)
                }
            }
        }
        .render_to(buffer);
    }
}

struct MoveRoomActionForm<'a> {
    tournament: &'a Tournament,
    round_ids: &'a [String],
    room_id: &'a str,
    source_debate_id: Option<&'a str>,
    target_debate_id: Option<&'a str>,
    label: String,
    disabled: bool,
}

impl Renderable for MoveRoomActionForm<'_> {
    fn render_to(
        &self,
        buffer: &mut hypertext::Buffer<hypertext::context::Node>,
    ) {
        maud! {
            form class="draw-move-form" method="post" action=(format!("/tournaments/{}/rounds/draws/edit/move_room", self.tournament.id)) hx-post=(format!("/tournaments/{}/rounds/draws/edit/move_room?partial=true", self.tournament.id))
                hx-target="#draw-allocator" hx-swap="outerHTML" {
                input type="hidden" name="room_id" value=(self.room_id);
                input type="hidden" name="from_debate_id" value=(self.source_debate_id.unwrap_or(""));
                input type="hidden" name="to_debate_id" value=(self.target_debate_id.unwrap_or(""));
                @for round_id in self.round_ids {
                    input type="hidden" name="rounds" value=(round_id);
                }
                button class="btn btn-outline-secondary btn-sm" type="submit" disabled[self.disabled] {
                    (self.label)
                }
            }
        }
        .render_to(buffer);
    }
}

#[derive(Deserialize)]
pub struct ChannelQuery {
    rounds: Option<String>,
}

/// Provides a WebSocket channel which updates clients when the draw changes.
pub async fn draw_updates(
    ws: WebSocketUpgrade,
    Path(tournament_id): Path<String>,
    Query(query): Query<ChannelQuery>,
    Extension(pool): Extension<DbPool>,
    Extension(tx): Extension<tokio::sync::broadcast::Sender<Msg>>,
    user: User<false>,
) -> impl IntoResponse {
    let round_ids: Vec<String> = query
        .rounds
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let pool1 = pool.clone();
    let round_ids_clone = round_ids.clone();
    let user_id = user.id.clone();
    let setup_result = spawn_blocking(
        move || -> Result<_, crate::util_resp::FailureResponse> {
            let mut conn = pool1.get().map_err(|_| {
                crate::util_resp::FailureResponse::ServerError(())
            })?;
            let tournament = Tournament::fetch(&tournament_id, &mut conn)?;
            let access = TournamentAccess::resolve(
                &tournament.id,
                Some(&user.id),
                &mut conn,
            )?;
            if !can_allocate(&access) {
                return Err(
                    crate::util_resp::FailureResponse::Unauthorized(()),
                );
            }
            validate_round_ids(&tournament.id, &round_ids_clone, &mut conn)?;
            Ok((tournament, access))
        },
    )
    .await;
    let (tournament, initial_access) = match setup_result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => {
            return crate::util_resp::FailureResponse::ServerError(())
                .into_response();
        }
    };

    let rx = tx.subscribe();
    let tournament_id_str = tournament.id.clone();
    let round_ids = round_ids.clone();

    ws.on_upgrade(move |socket| {
        handle_socket(
            socket,
            rx,
            pool,
            tournament_id_str,
            round_ids,
            tournament,
            user_id,
            initial_access,
        )
    })
}

// History depends on other rounds, and institutional warnings depend on
// participant details. Redraw conservatively for either kind of change.
fn updates_allocator(msg: &Msg, tournament_id: &str) -> bool {
    msg.tournament.id == tournament_id
        && matches!(
            msg.inner,
            MsgContents::DrawUpdated(_) | MsgContents::ParticipantsUpdate
        )
}

async fn handle_socket(
    socket: ws::WebSocket,
    mut rx: Receiver<Msg>,
    pool: DbPool,
    tournament_id: String,
    round_ids: Vec<String>,
    tournament: Tournament,
    user_id: String,
    initial_access: TournamentAccess,
) {
    let (mut sender, mut receiver) = socket.split();

    let mut send_task = tokio::spawn(async move {
        let rights = |access: &TournamentAccess| {
            (
                access.allows(Permission::ManageJudgeAlloc),
                access.allows(Permission::ManageRoomAlloc),
                access.is_superuser(),
                access.allows(Permission::ViewConflicts),
            )
        };
        let mut last_rights = rights(&initial_access);
        let mut recheck = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(15),
            std::time::Duration::from_secs(15),
        );
        loop {
            let force_update = tokio::select! {
                _ = recheck.tick() => false,
                message = rx.recv() => match message {
                    Ok(msg) if updates_allocator(&msg, &tournament_id) => true,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                    Ok(_) => continue,
                    Err(_) => break,
                }
            };
            let pool1 = pool.clone();
            let tournament = tournament.clone();
            let round_ids = round_ids.clone();
            let user_id = user_id.clone();
            let rendered = spawn_blocking(move || {
                let mut conn = pool1.get().ok()?;
                let access = TournamentAccess::resolve(
                    &tournament.id,
                    Some(&user_id),
                    &mut conn,
                )
                .ok()?;
                if !can_allocate(&access) {
                    return None;
                }
                let count = rounds::table
                    .filter(rounds::tournament_id.eq(&tournament.id))
                    .filter(rounds::id.eq_any(&round_ids))
                    .count()
                    .get_result::<i64>(&mut conn)
                    .ok()?;
                if count as usize != round_ids.len() {
                    return None;
                }
                let current_rights = rights(&access);
                let html = if force_update || current_rights != last_rights {
                    Some(render_draw_allocator(
                        &access,
                        &tournament,
                        &round_ids,
                        &mut conn,
                    ))
                } else {
                    None
                };
                Some((current_rights, html))
            })
            .await
            .ok()
            .flatten();
            let revoked = rendered.is_none();
            let rendered = match rendered {
                Some((current_rights, html)) => {
                    last_rights = current_rights;
                    let Some(html) = html else { continue; };
                    html
                }
                None => r#"<div id="draw-allocator" hx-swap-oob="outerHTML" role="alert">Draw editor access is no longer available. Close and refresh the draw.</div>"#.into(),
            };
            if sender
                .send(ws::Message::Text(rendered.into()))
                .await
                .is_err()
                || revoked
            {
                break;
            }
        }
    });

    let mut recv_task = tokio::spawn(async move {
        while let Some(Ok(_msg)) = receiver.next().await {
            // keep alive
        }
    });

    tokio::select! {
        _ = (&mut send_task) => recv_task.abort(),
        _ = (&mut recv_task) => send_task.abort(),
    };
}

fn render_draw_allocator(
    access: &TournamentAccess,
    tournament: &Tournament,
    round_ids: &[String],
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> String {
    let draw =
        load_draw_allocator_context(&tournament.id, round_ids, conn).unwrap();

    DrawAllocatorPage {
        access,
        clashes: &draw.clashes,
        tournament,
        reprs: &draw.reprs,
        participants: &draw.participants,
        unallocated_rooms: &draw.unallocated_rooms,
        round_ids,
        state: DrawAllocatorState::Allocation,
        error: None,
        oob: true,
    }
    .render()
    .into_inner()
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Role {
    Trainee,
    Panelist,
    Chair,
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_char(match self {
            Role::Trainee => 'T',
            Role::Panelist => 'P',
            Role::Chair => 'C',
        })
    }
}

impl Role {
    fn label(&self) -> &'static str {
        match self {
            Self::Chair => "Chair",
            Self::Panelist => "Panelist",
            Self::Trainee => "Trainee",
        }
    }

    pub fn of_str(item: &str) -> Result<Self, String> {
        match item {
            "C" => Ok(Role::Chair),
            "P" => Ok(Role::Panelist),
            "T" => Ok(Role::Trainee),
            "" => Ok(Role::Panelist), // Default role
            _ => Err(format!("Invalid role: {}", item)),
        }
    }
}

#[derive(Deserialize, Default)]
pub struct DrawMutationQuery {
    #[serde(default)]
    partial: bool,
}

#[derive(Deserialize, Debug)]
pub struct MoveJudgeForm {
    snapshot_version: Option<String>,

    judge_id: String,
    to_debate_id: Option<String>,
    role: String,
    from_debate_id: Option<String>,
    change_key: Option<String>,
}

pub async fn move_judge(
    Path(tournament_id): Path<String>,
    Query(query): Query<DrawMutationQuery>,
    user: User<true>,
    Extension(tx): Extension<Sender<Msg>>,
    mut conn: Conn<true>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<MoveJudgeForm>,
) -> StandardResponse {
    let tournament = Tournament::fetch(&tournament_id, &mut *conn)?;
    tournament.check_user_has_permission(
        &user.id,
        Permission::ManageJudgeAlloc,
        &mut *conn,
    )?;

    let judge = match judges::table
        .filter(judges::id.eq(&form.judge_id))
        .filter(judges::tournament_id.eq(&tournament.id))
        .first::<Judge>(&mut *conn)
        .optional()
        .unwrap()
    {
        Some(j) => j,
        None => {
            return bad_request(maud! { "Judge not found" }.render());
        }
    };

    let submitted_source_debate_id =
        form.from_debate_id.as_deref().filter(|id| !id.is_empty());
    let to_debate_id = form.to_debate_id.as_deref().filter(|s| !s.is_empty());

    let source_round_seq = match submitted_source_debate_id {
        Some(debate_id) => {
            match debate_round_seq(debate_id, &tournament.id, &mut *conn) {
                Ok(seq) => Some(seq),
                Err(diesel::result::Error::NotFound) => {
                    return bad_request(
                        maud! { "Source debate not found" }.render(),
                    );
                }
                Err(e) => {
                    return bad_request(maud! { (e.to_string()) }.render());
                }
            }
        }
        None => None,
    };
    let target_round_seq = match to_debate_id {
        Some(debate_id) => {
            match debate_round_seq(debate_id, &tournament.id, &mut *conn) {
                Ok(seq) => Some(seq),
                Err(diesel::result::Error::NotFound) => {
                    return bad_request(
                        maud! { "Target debate not found" }.render(),
                    );
                }
                Err(e) => {
                    return bad_request(maud! { (e.to_string()) }.render());
                }
            }
        }
        None => None,
    };

    let affected_round_seq = match (source_round_seq, target_round_seq) {
        (Some(source), Some(target)) if source == target => source,
        (Some(_), Some(_)) => {
            return bad_request(
                maud! { "Source and target debates are not in the same round sequence" }
                    .render(),
            );
        }
        (Some(source), None) => source,
        (None, Some(target)) => target,
        (None, None) => {
            return bad_request(
                maud! { "No source or target debate specified" }.render(),
            );
        }
    };

    let round_ids =
        match round_ids_for_seq(&tournament.id, affected_round_seq, &mut *conn)
        {
            Ok(round_ids) => round_ids,
            Err(e) => {
                return bad_request(maud! { (e.to_string()) }.render());
            }
        };

    let conflict_redirect = || {
        let path = edit_path_with_error(&tournament_id, &round_ids, "conflict");
        see_other_ok(Redirect::to(&if query.partial {
            partial_href(&path)
        } else {
            path
        }))
    };

    let current = current_debate_for_judge_in_seq(
        &judge.id,
        &tournament.id,
        affected_round_seq,
        &mut *conn,
    )?;
    let source = current.as_deref();
    let mut snapshot = |id: Option<&str>| match id {
        Some(id) => panel_snapshot_for_debate_id(id, &mut *conn),
        None => Ok(unallocated_snapshot()),
    };
    let key = panel_change_key(&snapshot(source)?, &snapshot(to_debate_id)?);
    if form.snapshot_version.is_none()
        && (source != submitted_source_debate_id
            || form.change_key.as_deref() != Some(key.as_str()))
    {
        return conflict_redirect();
    }
    let role = Role::of_str(&form.role)
        .map_err(crate::util_resp::bad_request_from_string)?;
    let ids = [source, to_debate_id].into_iter().flatten().collect_vec();
    if ids.is_empty() {
        return bad_request(maud! { "Conflicting change: judge is already unallocated. Nothing was applied." }.render());
    }
    let label = |id: Option<&str>,
                 db: &mut diesel::SqliteConnection|
     -> QueryResult<String> {
        let Some(id) = id else {
            return Ok("unallocated".into());
        };
        let (round, number) = debates::table
            .inner_join(rounds::table)
            .filter(debates::id.eq(id))
            .select((rounds::name, debates::number))
            .first::<(String, i64)>(db)?;
        Ok(format!("{round} debate {number}"))
    };
    let mut plan = DeletionSet::default();
    if let Some(debate) = source {
        let assignment = judges_of_debate::table
            .filter(judges_of_debate::judge_id.eq(&judge.id))
            .filter(judges_of_debate::debate_id.eq(debate))
            .filter(judges_of_debate::tournament_id.eq(&tournament.id))
            .first::<crate::tournaments::participants::DebateJudge>(
                &mut *conn,
            )?;
        if source == to_debate_id
            && (assignment.status == "T") == (role == Role::Trainee)
        {
            plan.merge(DeletionSet::for_assignment(
                &tournament.id,
                debate,
                Some(&judge.id),
                false,
                &mut conn,
            )?);
            plan.remove_panel_member(&assignment);
        } else {
            plan.merge(assignment.collect_deletions(&mut conn)?);
        }
    }
    if let Some(target) = to_debate_id
        && source != to_debate_id
    {
        plan.merge(DeletionSet::for_assignment(
            &tournament.id,
            target,
            Some(&judge.id),
            true,
            &mut conn,
        )?);
    }
    let review = Review {
        deletion: false,

        title: format!(
            "Move judge {} from {} to {} ({})",
            judge.name,
            label(source, &mut conn)?,
            label(to_debate_id, &mut conn)?,
            role.label()
        ),
        action: format!("/tournaments/{tournament_id}/rounds/draws/edit/move"),
        cancel: edit_path(&tournament, &round_ids),
        fields: vec![
            ("judge_id", &judge.id),
            ("from_debate_id", source.unwrap_or("")),
            ("to_debate_id", to_debate_id.unwrap_or("")),
            ("role", &form.role),
            ("change_key", &key),
        ],
        snapshot_version: form.snapshot_version.as_deref(),

        surface: if query.partial {
            Surface::Allocator
        } else {
            Surface::Page
        },
    };
    if let Some(response) = review.check(plan, &tournament, &user, &mut conn)? {
        return response;
    }
    let transaction_result = conn.transaction(|conn| {
        if let Some(to_debate_id) = to_debate_id {
            let debate = debates::table
                .find(to_debate_id)
                .filter(debates::tournament_id.eq(&tournament.id))
                .first::<Debate>(conn)?;
            if role == Role::Chair {
                diesel::update(
                    judges_of_debate::table.filter(
                        judges_of_debate::debate_id
                            .eq(&debate.id)
                            .and(judges_of_debate::status.eq("C")),
                    ),
                )
                .set(judges_of_debate::status.eq(Role::Panelist.to_string()))
                .execute(conn)?;
            }

            diesel::insert_into(judges_of_debate::table)
                .values((
                    judges_of_debate::id.eq(Uuid::now_v7().to_string()),
                    judges_of_debate::debate_id.eq(debate.id),
                    judges_of_debate::judge_id.eq(judge.id),
                    judges_of_debate::status.eq(role.to_string()),
                    judges_of_debate::tournament_id.eq(tournament.id.clone()),
                ))
                .execute(conn)?;
        }
        Ok(())
    });

    match transaction_result {
        Ok(()) => {}
        Err(diesel::result::Error::NotFound) => {
            return bad_request(maud! { "Debate not found" }.render());
        }
        Err(e) => {
            return bad_request(maud! { (e.to_string()) }.render());
        }
    }

    DeletionSet::refresh(&ids, &tournament, &mut conn)?;
    for round_id in &round_ids {
        let _ = tx.send(Msg {
            tournament: tournament.clone(),
            inner: MsgContents::DrawUpdated(round_id.clone()),
        });
    }

    let path = edit_path_for_tournament_id(&tournament_id, &round_ids);
    see_other_ok(Redirect::to(&if query.partial {
        partial_href(&path)
    } else {
        path
    }))
}

#[derive(Deserialize, Debug)]
pub struct MoveRoomForm {
    room_id: String,
    from_debate_id: Option<String>,
    to_debate_id: Option<String>,
    rounds: Vec<String>,
}

pub async fn move_room(
    Path(tournament_id): Path<String>,
    Query(query): Query<DrawMutationQuery>,
    user: User<true>,
    Extension(tx): Extension<Sender<Msg>>,
    mut conn: Conn<true>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<MoveRoomForm>,
) -> StandardResponse {
    let tournament = Tournament::fetch(&tournament_id, &mut *conn)?;
    tournament.check_user_has_permission(
        &user.id,
        Permission::ManageRoomAlloc,
        &mut *conn,
    )?;

    let round_ids = form.rounds;
    validate_round_ids(&tournament.id, &round_ids, &mut *conn)?;
    if round_ids.is_empty() {
        return bad_request(maud! { "No rounds specified" }.render());
    }

    let room = match rooms::table
        .filter(rooms::id.eq(&form.room_id))
        .filter(rooms::tournament_id.eq(&tournament.id))
        .first::<Room>(&mut *conn)
        .optional()
        .unwrap()
    {
        Some(room) => room,
        None => return bad_request(maud! { "Room not found" }.render()),
    };

    let to_debate_id = form.to_debate_id.as_deref().filter(|s| !s.is_empty());
    let _submitted_source_debate_id =
        form.from_debate_id.as_deref().filter(|s| !s.is_empty());

    let transaction_result = conn.transaction(|conn| {
        let source_debate = debates::table
            .filter(debates::tournament_id.eq(&tournament.id))
            .filter(debates::round_id.eq_any(&round_ids))
            .filter(debates::room_id.eq(Some(room.id.clone())))
            .first::<Debate>(conn)
            .optional()?;

        let target_debate = match to_debate_id {
            Some(to_debate_id) => Some(
                debates::table
                    .filter(debates::tournament_id.eq(&tournament.id))
                    .filter(debates::round_id.eq_any(&round_ids))
                    .filter(debates::id.eq(to_debate_id))
                    .first::<Debate>(conn)?,
            ),
            None => None,
        };

        if source_debate.is_none() && target_debate.is_none() {
            return Err(diesel::result::Error::NotFound);
        }

        if source_debate.as_ref().map(|d| d.id.as_str()) == to_debate_id {
            return Ok(());
        }

        let displaced_room_id = target_debate
            .as_ref()
            .and_then(|debate| debate.room_id.clone());

        diesel::update(
            debates::table
                .filter(debates::tournament_id.eq(&tournament.id))
                .filter(debates::round_id.eq_any(&round_ids))
                .filter(debates::room_id.eq(Some(room.id.clone()))),
        )
        .set(debates::room_id.eq(None::<String>))
        .execute(conn)?;

        if let (Some(source_debate), Some(displaced_room_id)) =
            (&source_debate, displaced_room_id.as_ref())
        {
            if displaced_room_id != &room.id {
                diesel::update(
                    debates::table.filter(debates::id.eq(&source_debate.id)),
                )
                .set(debates::room_id.eq(Some(displaced_room_id.clone())))
                .execute(conn)?;
            }
        }

        if let Some(target_debate) = target_debate {
            diesel::update(
                debates::table.filter(debates::id.eq(&target_debate.id)),
            )
            .set(debates::room_id.eq(Some(room.id.clone())))
            .execute(conn)?;
        }

        Ok(())
    });

    match transaction_result {
        Ok(()) => {}
        Err(diesel::result::Error::NotFound) => {
            return bad_request(maud! { "Debate not found" }.render());
        }
        Err(e) => return bad_request(maud! { (e.to_string()) }.render()),
    }

    for round_id in &round_ids {
        let _ = tx.send(Msg {
            tournament: tournament.clone(),
            inner: MsgContents::DrawUpdated(round_id.clone()),
        });
    }

    let path = edit_path_for_tournament_id(&tournament_id, &round_ids);
    see_other_ok(Redirect::to(&if query.partial {
        partial_href(&path)
    } else {
        path
    }))
}

#[derive(Deserialize)]
pub struct ChangeRoleForm {
    snapshot_version: Option<String>,

    judge_id: String,
    debate_id: String,
    role: String,
    rounds: Vec<String>,
}

/// Handles changing a judge's role in a debate
pub async fn change_judge_role(
    Path(tournament_id): Path<String>,
    user: User<true>,
    Extension(tx): Extension<Sender<Msg>>,
    mut conn: Conn<true>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<ChangeRoleForm>,
) -> StandardResponse {
    let tournament = Tournament::fetch(&tournament_id, &mut *conn)?;
    tournament.check_user_has_permission(
        &user.id,
        Permission::ManageJudgeAlloc,
        &mut *conn,
    )?;

    let round_ids = form.rounds;
    validate_round_ids(&tournament.id, &round_ids, &mut *conn)?;

    let debate = debates::table
        .filter(debates::id.eq(&form.debate_id))
        .filter(debates::tournament_id.eq(&tournament.id))
        .filter(debates::round_id.eq_any(&round_ids))
        .first::<Debate>(&mut *conn)?;
    let role = Role::of_str(&form.role)
        .map_err(crate::util_resp::bad_request_from_string)?;

    let ids = [debate.id.as_str()];
    let name = judges::table
        .find(&form.judge_id)
        .filter(judges::tournament_id.eq(&tournament_id))
        .select(judges::name)
        .first::<String>(&mut *conn)?;
    let assignment = judges_of_debate::table
        .filter(judges_of_debate::judge_id.eq(&form.judge_id))
        .filter(judges_of_debate::debate_id.eq(&debate.id))
        .filter(judges_of_debate::tournament_id.eq(&tournament.id))
        .first::<crate::tournaments::participants::DebateJudge>(&mut *conn)?;
    let invalidate_ballots =
        (assignment.status == "T") != (role == Role::Trainee);
    let plan = DeletionSet::for_assignment(
        &tournament.id,
        &debate.id,
        Some(&form.judge_id),
        invalidate_ballots,
        &mut conn,
    )?;
    let mut fields: Vec<(&str, &str)> =
        round_ids.iter().map(|r| ("rounds", r.as_str())).collect();
    fields.extend([
        ("judge_id", form.judge_id.as_str()),
        ("debate_id", debate.id.as_str()),
        ("role", form.role.as_str()),
    ]);
    let review = Review {
        deletion: false,

        title: format!(
            "Change judge role for {name} to {} in debate {}",
            role.label(),
            debate.number
        ),
        action: format!("/tournaments/{tournament_id}/rounds/draws/edit/role"),
        cancel: edit_path(&tournament, &round_ids),
        fields,
        snapshot_version: form.snapshot_version.as_deref(),

        surface: Surface::Page,
    };
    if let Some(response) = review.check(plan, &tournament, &user, &mut conn)? {
        return response;
    }
    conn.transaction::<_, diesel::result::Error, _>(|conn| {
        let assignment_id = judges_of_debate::table
            .inner_join(judges::table)
            .filter(judges_of_debate::judge_id.eq(&form.judge_id))
            .filter(judges_of_debate::debate_id.eq(&debate.id))
            .filter(judges_of_debate::tournament_id.eq(&tournament.id))
            .filter(judges::tournament_id.eq(&tournament.id))
            .select(judges_of_debate::id)
            .first::<String>(conn)?;

        if role == Role::Chair {
            diesel::update(
                judges_of_debate::table
                    .filter(judges_of_debate::tournament_id.eq(&tournament.id))
                    .filter(judges_of_debate::debate_id.eq(&debate.id))
                    .filter(judges_of_debate::id.ne(&assignment_id))
                    .filter(judges_of_debate::status.eq("C")),
            )
            .set(judges_of_debate::status.eq(Role::Panelist.to_string()))
            .execute(conn)?;
        }
        let changed = diesel::update(
            judges_of_debate::table
                .filter(judges_of_debate::id.eq(&assignment_id))
                .filter(judges_of_debate::tournament_id.eq(&tournament.id))
                .filter(judges_of_debate::debate_id.eq(&debate.id)),
        )
        .set(judges_of_debate::status.eq(role.to_string()))
        .execute(conn)?;
        if changed != 1 {
            return Err(diesel::result::Error::NotFound);
        }
        Ok(())
    })?;

    DeletionSet::refresh(&ids, &tournament, &mut conn)?;
    for round_id in &round_ids {
        let _ = tx.send(Msg {
            tournament: tournament.clone(),
            inner: MsgContents::DrawUpdated(round_id.clone()),
        });
    }

    see_other_ok(Redirect::to(&edit_path_for_tournament_id(
        &tournament_id,
        &round_ids,
    )))
}

#[derive(Deserialize, Debug)]
pub struct MoveTeamForm {
    snapshot_version: Option<String>,

    team1_id: String,
    team2_id: String,
    rounds: Vec<String>,
}

pub async fn move_team(
    Path(tournament_id): Path<String>,
    Query(query): Query<DrawMutationQuery>,
    user: User<true>,
    Extension(tx): Extension<Sender<Msg>>,
    mut conn: Conn<true>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<MoveTeamForm>,
) -> StandardResponse {
    let tournament = Tournament::fetch(&tournament_id, &mut *conn)?;
    tournament.check_user_is_superuser(&user.id, &mut *conn)?;

    let round_ids = form.rounds;
    validate_round_ids(&tournament.id, &round_ids, &mut *conn)?;

    if form.team1_id == form.team2_id {
        return bad_request(maud! { "Select two different teams." }.render());
    }
    let mut resolve =
        |id: &str| -> Result<_, crate::util_resp::FailureResponse> {
            use crate::schema::{institutions, teams};
            let mut matches = teams_of_debate::table
                .inner_join(debates::table)
                .inner_join(teams::table.left_join(institutions::table))
                .filter(teams_of_debate::team_id.eq(id))
                .filter(teams_of_debate::tournament_id.eq(&tournament.id))
                .filter(teams::tournament_id.eq(&tournament.id))
                .filter(debates::tournament_id.eq(&tournament.id))
                .filter(debates::round_id.eq_any(&round_ids))
                .select((
                    teams_of_debate::all_columns,
                    teams::name,
                    institutions::code.nullable(),
                    debates::number,
                ))
                .load::<(DebateTeam, String, Option<String>, i64)>(
                    &mut *conn,
                )?;
            if matches.len() != 1 {
                return Err(crate::util_resp::bad_request_from_string(
                    "Expected one draw slot per team.".into(),
                ));
            }
            let (slot, name, code, number) = matches.pop().unwrap();
            let name = match code {
                Some(code) => format!("{code} {name}"),
                None => name,
            };
            Ok((slot, name, number))
        };
    let (team1_debate_team, first, a) = resolve(&form.team1_id)?;
    let (team2_debate_team, second, b) = resolve(&form.team2_id)?;
    let ids = [
        team1_debate_team.debate_id.as_str(),
        team2_debate_team.debate_id.as_str(),
    ];
    let mut plan = team1_debate_team.collect_deletions(&mut conn)?;
    plan.merge(team2_debate_team.collect_deletions(&mut conn)?);

    let mut fields: Vec<(&str, &str)> =
        round_ids.iter().map(|r| ("rounds", r.as_str())).collect();
    fields.extend([
        ("team1_id", form.team1_id.as_str()),
        ("team2_id", form.team2_id.as_str()),
    ]);
    let review = Review {
        deletion: false,

        title: format!(
            "Swap teams {first} (debate {a}) and {second} (debate {b})"
        ),
        action: format!(
            "/tournaments/{tournament_id}/rounds/draws/edit/move_team"
        ),
        cancel: edit_path(&tournament, &round_ids),
        fields,
        snapshot_version: form.snapshot_version.as_deref(),

        surface: if query.partial {
            Surface::Allocator
        } else {
            Surface::Page
        },
    };
    if let Some(response) = review.check(plan, &tournament, &user, &mut conn)? {
        return response;
    }
    let transaction_result = conn.transaction(|conn| {
        let temp_debate_id = team1_debate_team.debate_id.clone();
        for (slot, team) in [
            (&team1_debate_team, &team2_debate_team.team_id),
            (&team2_debate_team, &team1_debate_team.team_id),
        ] {
            let mut replacement = slot.clone();
            replacement.team_id = team.clone();
            diesel::insert_into(teams_of_debate::table)
                .values(&replacement)
                .execute(conn)?;
        }

        // after switching, we need to update the state (eg pullup flags) of the
        // debates we just modified
        if temp_debate_id != team2_debate_team.debate_id {
            let affected_debates =
                [&temp_debate_id, &team2_debate_team.debate_id];
            let affected_rounds = rounds::table
                .filter(
                    rounds::id.eq_any(
                        debates::table
                            .filter(debates::id.eq_any(affected_debates))
                            .select(debates::round_id),
                    ),
                )
                .load::<Round>(conn)?;

            for round in affected_rounds {
                update_pullups(&round.id, conn)?;
            }
        }

        Ok(())
    });

    match transaction_result {
        Ok(()) => {}
        Err(diesel::result::Error::NotFound) => {
            return bad_request(maud! { "Team not found in draw." }.render());
        }
        Err(e) => {
            return bad_request(maud! { (e.to_string()) }.render());
        }
    };

    DeletionSet::refresh(&ids, &tournament, &mut conn)?;
    for round_id in &round_ids {
        let _ = tx.send(Msg {
            tournament: tournament.clone(),
            inner: MsgContents::DrawUpdated(round_id.clone()),
        });
    }

    let path = edit_path_for_tournament_id(&tournament_id, &round_ids);
    see_other_ok(Redirect::to(&if query.partial {
        partial_href(&path)
    } else {
        path
    }))
}
