use std::collections::BTreeSet;

use diesel::prelude::*;
use hypertext::prelude::*;
use serde_json::json;
use std::hash::{DefaultHasher, Hash, Hasher};

use crate::{
    auth::User,
    schema::rounds,
    template::Page,
    tournaments::{
        Tournament,
        rounds::{Round, ballots::update_debate_status, draws::DebateRepr},
        standings::compute::refresh_saved_standings,
    },
    util_resp::{FailureResponse, StandardResponse, success},
};

type Result<T> = std::result::Result<T, FailureResponse>;

mod assignment;
mod categories;
mod items;
mod plan;
mod rooms;
pub(crate) use plan::{Delete, DeletionSet};
pub(crate) mod judge;
pub(crate) mod team;

pub(super) use assignment::RoundResults;

impl DeletionSet {
    pub(super) fn refresh(
        ids: &[&str],
        t: &Tournament,
        db: &mut SqliteConnection,
    ) -> Result<()> {
        for id in ids.iter().copied().collect::<BTreeSet<_>>() {
            let debate = DebateRepr::try_fetch(id, db)?;
            let round = Round::fetch(&t.id, &debate.debate.round_id, db)?;
            update_debate_status(&debate, t, &round, db);
        }
        Ok(())
    }

    fn apply(&self, t: &Tournament, db: &mut SqliteConnection) -> Result<()> {
        self.execute(db)?;
        for rid in &self.reopen {
            diesel::update(rounds::table.find(rid))
                .set((
                    rounds::completed.eq(false),
                    rounds::results_published_at
                        .eq(None::<chrono::NaiveDateTime>),
                ))
                .execute(db)?;
        }
        if !self.reopen.is_empty() {
            refresh_saved_standings(&t.id, db)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Surface {
    Page,
    Modal,
    Allocator,
}

pub(super) struct Review<'a> {
    pub deletion: bool,

    pub title: String,
    pub action: String,
    pub cancel: String,
    pub fields: Vec<(&'static str, &'a str)>,
    pub snapshot_version: Option<&'a str>,

    pub surface: Surface,
}

#[derive(serde::Deserialize)]
pub(crate) struct DeleteForm {
    pub snapshot_version: Option<String>,
}

impl DeleteForm {
    pub(super) fn review(
        &self,
        title: String,
        action: String,
        cancel: String,
        modal: bool,
    ) -> Review<'_> {
        Review {
            deletion: true,

            title,
            action,
            cancel,
            fields: vec![],
            snapshot_version: self.snapshot_version.as_deref(),

            surface: if modal { Surface::Modal } else { Surface::Page },
        }
    }
}

impl Review<'_> {
    pub(super) fn check<const TX: bool>(
        self,
        mut plan: DeletionSet,
        t: &Tournament,
        user: &User<TX>,
        db: &mut SqliteConnection,
    ) -> Result<Option<StandardResponse>> {
        let response = self.preview(&mut plan, t, user, db)?;
        if response.is_none() {
            plan.apply(t, db)?;
        }
        Ok(response)
    }

    pub(super) fn preview<const TX: bool>(
        &self,
        plan: &mut DeletionSet,
        t: &Tournament,
        user: &User<TX>,
        db: &mut SqliteConnection,
    ) -> Result<Option<StandardResponse>> {
        if !plan.detach_rooms.is_empty() {
            plan.effects.push(format!(
                "Debates left without a room: {}.",
                plan.detach_rooms.len()
            ));
        }
        if self.deletion
            || !plan.ballots.is_empty()
            || !plan.effects.is_empty()
            || self.snapshot_version.is_some()
        {
            t.check_user_is_superuser(&user.id, db)?;
        }
        let ready = !plan.is_blocked();
        if ready
            && !self.deletion
            && plan.ballots.is_empty()
            && plan.effects.is_empty()
            && self.snapshot_version.is_none()
        {
            return Ok(None);
        }
        let fields: Vec<_> = self
            .fields
            .iter()
            .filter(|(k, _)| *k != "change_key")
            .collect();
        let items = if ready {
            plan.deletion_items(&t.id, db)?
        } else {
            Vec::new()
        };
        let snapshot = json!({
            "actor":user.id,"tournament":t.id,"title":self.title,"action":self.action,
            "fields":fields,"groups":items,"plan":plan
        }).to_string();
        let mut hasher = DefaultHasher::new();
        snapshot.hash(&mut hasher);
        let snapshot_version = hasher.finish().to_string();
        if ready && self.snapshot_version == Some(snapshot_version.as_str()) {
            return Ok(None);
        }

        let allocator = self.surface == Surface::Allocator;
        let cancel = self.cancel.as_str();
        let body = maud! {
            div id=(if allocator { "draw-allocator" } else { "edit-review" }) class="container py-4" {
                @if self.snapshot_version.is_some() {
                    div class="alert alert-warning" role="alert" {
                        "The details changed since your review. Nothing was applied. Check the updated details before continuing."
                    }
                }
                @if self.deletion && !ready {
                    h1 { "Cannot delete" }
                    p class="lead" { (self.title) "?" }
                } @else if self.deletion {
                    h1 { "Confirm deletion" }
                    p class="lead" { (self.title) "?" }
                } @else {
                    h2 { (self.title) }
                }
                @if ready && !items.is_empty() {
                    p class="mb-2" {
                        @if plan.ballots.is_empty() { "The following will be deleted:" }
                        @else { "The following will be permanently deleted:" }
                    }
                    ul class="list-unstyled mb-3" {
                        @for (label, details) in &items {
                            @if details.len() > 5 {
                                li class="mb-1" {
                                    details class="deletion-group" {
                                        summary class="deletion-pill" { strong { (label) } " · " (details.len()) }
                                        ul class="my-2" {
                                            @for detail in details { li { (detail) } }
                                        }
                                    }
                                }
                            } @else {
                                @for detail in details {
                                    li class="mb-1" {
                                        span class="deletion-pill" { strong { (label) } " · " (detail) }
                                    }
                                }
                            }
                        }
                    }
                }
                @if ready {
                    @for effect in &plan.effects { p class="mb-2" { (effect) } }
                }
                @for blocker in &plan.blocked { div class="alert alert-danger" { (blocker) } }
                @for (round_id, message) in &plan.draw_blockers {
                    div class="alert alert-danger" {
                        (message) " "
                        a class="btn btn-sm btn-outline-danger rounded-pill ms-1"
                            href=(crate::tournaments::rounds::manage::draw_edit::edit_path(t, std::slice::from_ref(round_id))) {
                            "Edit draw →"
                        }
                    }
                }
                @if ready {
                    @if plan.effects.is_empty() && items.is_empty() { p { "No ballots or results need to be removed." } }
                    form action=(self.action) method="post" class="d-flex flex-wrap gap-2 align-items-center" {
                        @for (key, value) in &self.fields { input type="hidden" name=(key) value=(value); }
                        input type="hidden" name="snapshot_version" value=(snapshot_version);
                        button type="submit" class="btn btn-danger" {
                            @if self.deletion { "Confirm deletion" } @else { "Confirm and apply changes" }
                        }
                        a class="btn btn-outline-secondary" href=(cancel) { "Cancel" }
                    }
                } @else {
                    a class="btn btn-outline-secondary mt-2" href=(cancel) { "Cancel" }
                }
            }
        };
        Ok(Some(if self.surface == Surface::Modal {
            success(
                crate::ui::presentation::modal(
                    "Review changes",
                    &self.cancel,
                    body,
                )
                .render(),
            )
        } else if allocator {
            success(body.render())
        } else {
            success(
                Page::new()
                    .user(user.clone())
                    .tournament(t.clone())
                    .body(body)
                    .render(),
            )
        }))
    }
}
