use axum::{
    Extension,
    extract::{Path, Query},
    response::Redirect,
};
use diesel::prelude::*;
use hypertext::prelude::*;
use serde::Deserialize;
use tokio::{sync::broadcast::Sender, task::spawn_blocking};

use crate::{
    auth::User,
    msg::{Msg, MsgContents},
    schema::rounds,
    state::{Conn, DbPool},
    template::Page,
    tournaments::{
        Tournament,
        config::EliminationDrawAlgorithm,
        deletions::{Delete, Review, Surface},
        rounds::{
            Round,
            draws::RoundDrawRepr,
            draws::manage::drawalgs::{self, MakeDrawError, do_draw},
        },
        standings::compute::refresh_saved_standings,
    },
    util_resp::{
        StandardResponse, bad_request, err_not_found, see_other_ok, success,
    },
};

#[derive(Deserialize)]
pub struct DrawCreateQuery {
    #[serde(default)]
    modal: bool,
}

#[derive(Default, Deserialize)]
struct DrawCreateForm {
    elimination_draw_algorithm: Option<EliminationDrawAlgorithm>,
    snapshot_version: Option<String>,
}

fn algorithm_picker(
    selected: EliminationDrawAlgorithm,
    opening_elimination: bool,
) -> impl Renderable {
    maud! {
        @if opening_elimination {
            div class="mb-3" {
                label for="elimination-draw-algorithm" class="form-label" {
                    "Opening-round pairing algorithm"
                }
                select id="elimination-draw-algorithm" name="elimination_draw_algorithm" class="form-select" {
                    @for algorithm in EliminationDrawAlgorithm::ALL {
                        option value=(algorithm.as_str()) selected[algorithm == selected] {
                            (algorithm.label())
                        }
                    }
                }
                div class="form-text" {
                    "Fold reverses alternating seed bands; Slide pairs corresponding seeds "
                    "across bands; Adjacent groups consecutive seeds; Random shuffles qualifiers. "
                    "The choice is saved as the tournament default after successful generation. "
                    "Changing it later does not reseed existing brackets."
                }
            }
        }
    }
}

fn generation_form<'a>(
    tournament: &'a Tournament,
    round: &'a Round,
    opening_elimination: bool,
    modal: bool,
    error: Option<&'a str>,
) -> impl Renderable + 'a {
    let tournament_id = &tournament.id;
    let selected =
        EliminationDrawAlgorithm::parse(&tournament.elimination_draw_algorithm)
            .unwrap_or_default();
    let action = format!(
        "/tournaments/{tournament_id}/rounds/{}/draws/create?modal={modal}",
        round.id
    );
    let button = if round.draw_status == "none" {
        "Generate draw"
    } else {
        "Review draw replacement"
    };
    maud! {
        @if let Some(error) = error { div class="alert alert-danger" role="alert" { (error) } }
        @if round.is_elim() {
            p {
                "The first elimination round uses the chosen pairing algorithm and break ranks. Later rounds preserve "
                "the bracket by pairing advancing teams according to previous debate numbers, "
                "without reseeding. All qualifying teams must be marked available."
            }
            p class="text-muted" {
                "Partial breaks and byes are not supported."
            }
        }
        @if round.draw_status != "none" {
            div class="alert alert-warning" role="alert" {
                "A draw already exists. Review what will be deleted before replacing it."
            }
        }
        @if modal {
            form method="post" action=(&action) hx-post=(&action) hx-target="#ui-modal" hx-swap="innerHTML" {
                (algorithm_picker(selected, opening_elimination))
                button type="submit" class="btn btn-primary" { (button) }
            }
        } @else {
            form method="post" action=(&action) {
                (algorithm_picker(selected, opening_elimination))
                button type="submit" class="btn btn-primary" { (button) }
            }
        }
    }
}

pub async fn generate_draw_page(
    Path((tournament_id, round_id)): Path<(String, String)>,
    Query(query): Query<DrawCreateQuery>,
    user: User<true>,
    mut conn: Conn<true>,
) -> StandardResponse {
    let tournament = Tournament::fetch(&tournament_id, &mut *conn)?;
    tournament.check_user_is_superuser(&user.id, &mut *conn)?;
    let round = rounds::table
        .filter(rounds::id.eq(&round_id))
        .filter(rounds::tournament_id.eq(&tournament.id))
        .first::<Round>(&mut *conn)?;
    let opening = round.is_elim()
        && drawalgs::previous_elimination_round_in_break_category(
            &round, &mut *conn,
        )
        .is_none();
    generation_response(&tournament, &round, opening, query.modal, None, user)
}

fn generation_response<const TX: bool>(
    tournament: &Tournament,
    round: &Round,
    opening_elimination: bool,
    modal: bool,
    error: Option<&str>,
    user: User<TX>,
) -> StandardResponse {
    let form =
        generation_form(tournament, round, opening_elimination, modal, error);
    let return_url =
        format!("/tournaments/{}/rounds/{}/draw", tournament.id, round.seq);
    if modal {
        success(
            crate::ui::presentation::modal("Generate draw", &return_url, form)
                .render(),
        )
    } else {
        let page = Page::new()
            .tournament(tournament.clone())
            .user(user)
            .body(maud! { div class="container py-4" {
                h1 { "Generate draw: " (round.name) }
                (form)
                a href=(&return_url) { "Return to draw" }
            } })
            .render();
        if error.is_some() {
            bad_request(page)
        } else {
            success(page)
        }
    }
}

pub async fn do_generate_draw(
    Path((tournament_id, round_id)): Path<(String, String)>,
    Query(query): Query<DrawCreateQuery>,
    user: User<false>,
    Extension(pool): Extension<DbPool>,
    Extension(tx): Extension<Sender<Msg>>,
    body: axum::body::Bytes,
) -> StandardResponse {
    let pool: DbPool = pool.clone();
    let round_id_clone = round_id.to_string();
    let tournament_id_clone = tournament_id.to_string();
    let reviewer = user.clone();
    // Preserve support for legacy empty-body POSTs as well as HTML forms.
    // Unlike an optional Form extractor, malformed choices are not ignored.
    let form = serde_urlencoded::from_bytes::<DrawCreateForm>(&body);

    enum DrawResult {
        Success(Tournament, Round),
        DrawError(MakeDrawError, Tournament, Round),
        AuthError(StandardResponse),
        Review(StandardResponse),
        PriorIncompleteRoundError(Round, Tournament),
    }

    let user_id = user.id.clone();

    let generation_pool = pool.clone();
    let result = spawn_blocking(move || {
        let mut conn = match generation_pool.get() {
            Ok(conn) => conn,
            Err(_) => {
                return DrawResult::AuthError(Err(
                    crate::util_resp::FailureResponse::ServerError(()),
                ));
            }
        };

        let mut tournament =
            match Tournament::fetch(&tournament_id_clone, &mut conn) {
                Ok(t) => t,
                Err(e) => return DrawResult::AuthError(Err(e)),
            };
        if let Err(e) = tournament.check_user_is_superuser(&user_id, &mut conn)
        {
            return DrawResult::AuthError(Err(e));
        }

        let round = match rounds::table
            .filter(rounds::id.eq(&round_id_clone))
            .filter(rounds::tournament_id.eq(&tournament.id))
            .first::<Round>(&mut conn)
            .optional()
        {
            Ok(Some(t)) => t,
            Err(error) => return DrawResult::AuthError(Err(error.into())),
            Ok(None) => {
                return DrawResult::AuthError(err_not_found());
            }
        };

        let form = match form {
            Ok(form) => form,
            Err(error) => {
                return DrawResult::DrawError(
                    MakeDrawError::InvalidConfiguration(format!(
                        "Invalid opening-round algorithm selection: {error}"
                    )),
                    tournament,
                    round,
                );
            }
        };
        if let Some(algorithm) = form.elimination_draw_algorithm {
            if !round.is_elim()
                || drawalgs::previous_elimination_round_in_break_category(
                    &round, &mut conn,
                )
                .is_some()
            {
                return DrawResult::DrawError(
                    MakeDrawError::InvalidConfiguration(
                        "The pairing algorithm can only be selected for the \
                         first elimination round in a break category."
                            .to_string(),
                    ),
                    tournament,
                    round,
                );
            }
            tournament.elimination_draw_algorithm =
                algorithm.as_str().to_string();
        }

        if round.completed || round.results_published_at.is_some() {
            return DrawResult::DrawError(
                MakeDrawError::InvalidConfiguration(
                    "completed rounds cannot have their draw regenerated"
                        .to_string(),
                ),
                tournament,
                round,
            );
        }

        if let Some(round) =
            round.preceeding_incomplete_round_of_lowest_seq(&mut conn)
        {
            return DrawResult::PriorIncompleteRoundError(round, tournament);
        }

        let review = || Review {
            deletion: false,

            title: format!("Regenerate draw for {}", round.name),
            action: format!(
                "/tournaments/{}/rounds/{}/draws/create?modal={}",
                tournament.id, round.id, query.modal
            ),
            cancel: format!(
                "/tournaments/{}/rounds/{}/draw",
                tournament.id, round.seq
            ),
            fields: form
                .elimination_draw_algorithm
                .map(|a| ("elimination_draw_algorithm", a.as_str()))
                .into_iter()
                .collect(),
            snapshot_version: form.snapshot_version.as_deref(),
            surface: if query.modal {
                Surface::Modal
            } else {
                Surface::Page
            },
        };
        let collect = |db: &mut SqliteConnection| {
            let current = Round::fetch(&tournament.id, &round.id, db)?;
            let draw = RoundDrawRepr::of_round(current, db);
            let mut plan = draw.collect_deletions(db)?;
            let replacing =
                !draw.debates.is_empty() || draw.round.draw_status != "none";
            if replacing {
                plan.effects.push(
                    "The replacement draw will be saved as a draft.".into(),
                );
            }
            Ok::<_, crate::util_resp::FailureResponse>((plan, replacing))
        };
        let preview = conn.transaction(|db| {
            let (mut plan, _) = collect(db)?;
            review().preview(&mut plan, &tournament, &reviewer, db)
        });
        match preview {
            Ok(Some(response)) => return DrawResult::Review(response),
            Err(error) => return DrawResult::AuthError(Err(error)),
            Ok(None) => {}
        }
        let draw_result = do_draw(
            tournament.clone(),
            &round,
            Box::new(drawalgs::general::make_inround_draw),
            &mut *conn,
            |db| {
                tournament.check_user_is_superuser(&reviewer.id, db)?;
                let (plan, replacing) = collect(db)?;
                let response =
                    review().check(plan, &tournament, &reviewer, db)?;
                if replacing && response.is_none() {
                    refresh_saved_standings(&tournament.id, db)?;
                }
                Ok(response)
            },
        );

        match draw_result {
            Ok(None) => DrawResult::Success(tournament, round),
            Ok(Some(response)) => DrawResult::Review(response),
            Err(e) => DrawResult::DrawError(e, tournament, round),
        }
    })
    .await
    .map_err(|_| crate::util_resp::FailureResponse::ServerError(()))?;

    match result {
        DrawResult::Success(tournament, round) => {
            let _ = tx.send(Msg {
                tournament: tournament.clone(),
                inner: MsgContents::DrawUpdated(round.id.clone()),
            });
            let path = format!(
                "/tournaments/{tournament_id}/rounds/{}/draw",
                round.seq
            );
            if query.modal {
                crate::util_resp::hx_redirect(path)
            } else {
                see_other_ok(Redirect::to(&path))
            }
        }
        DrawResult::Review(response) | DrawResult::AuthError(response) => {
            response
        }
        DrawResult::DrawError(error, tournament, round) => {
            let mut conn = pool.get().map_err(|_| {
                crate::util_resp::FailureResponse::ServerError(())
            })?;
            let opening = round.is_elim()
                && drawalgs::previous_elimination_round_in_break_category(
                    &round, &mut conn,
                )
                .is_none();
            let message = match error {
                MakeDrawError::InvalidConfiguration(message) => format!("Invalid configuration: {message}"),
                MakeDrawError::InvalidTeamCount(message) => format!("Wrong number of teams: {message}"),
                MakeDrawError::AlreadyInProgress => "Draw generation is already in progress. Please wait before retrying.".into(),
                MakeDrawError::TicketExpired => "Draw generation was cancelled.".into(),
                MakeDrawError::Panic => "Internal application error.".into(),
            };
            generation_response(
                &tournament,
                &round,
                opening,
                query.modal,
                Some(&message),
                user,
            )
        }
        DrawResult::PriorIncompleteRoundError(previous, tournament) => {
            let mut conn = pool.get().map_err(|_| {
                crate::util_resp::FailureResponse::ServerError(())
            })?;
            let round = rounds::table
                .filter(rounds::id.eq(&round_id))
                .filter(rounds::tournament_id.eq(&tournament_id))
                .first::<Round>(&mut conn)?;
            let opening = round.is_elim()
                && drawalgs::previous_elimination_round_in_break_category(
                    &round, &mut conn,
                )
                .is_none();
            let message = format!(
                "Previous round {} must be marked as completed first.",
                previous.name
            );
            generation_response(
                &tournament,
                &round,
                opening,
                query.modal,
                Some(&message),
                user,
            )
        }
    }
}
