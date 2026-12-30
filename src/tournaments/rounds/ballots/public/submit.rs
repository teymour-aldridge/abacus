use crate::tournaments::rounds::ballots::form::QsForm;
use axum::extract::Path;
use axum::response::Redirect;
use chrono::Utc;
use diesel::{connection::LoadConnection, prelude::*, sqlite::Sqlite};
use hypertext::{Renderable, maud, prelude::*};
use uuid::Uuid;

use crate::{
    auth::User,
    schema::{ballots, debates, judges_of_debate, rounds},
    state::Conn,
    template::Page,
    tournaments::{
        Tournament,
        participants::{Judge, TournamentParticipants},
        rounds::{
            Round,
            ballots::{
                BallotMetadata, BallotRepr, form::fields_of_single_ballot_form,
                manage::edit::BallotForm, update_debate_status,
            },
            draws::{Debate, DebateRepr},
        },
    },
    ui::alert::ErrorAlert,
    util_resp::{
        FailureResponse, StandardResponse, bad_request, err_not_found,
        see_other_ok, success,
    },
};

/// Page judges use to submit ballots. They are directed here from their private
/// URL page.
pub async fn submit_ballot_page(
    Path((tournament_id, private_url, round_id)): Path<(
        String,
        String,
        String,
    )>,
    user: Option<User<true>>,
    mut conn: Conn<true>,
) -> StandardResponse {
    let tournament = Tournament::fetch(&tournament_id, &mut *conn)?;
    let judge =
        Judge::of_private_url(&private_url, &tournament.id, &mut *conn)?;
    let round = Round::fetch(&tournament_id, &round_id, &mut *conn)?;

    check_round_released(
        &tournament_id,
        user.clone(),
        &mut *conn,
        &tournament,
        &round,
    )?;

    check_round_not_completed(
        &tournament_id,
        user.clone(),
        &mut *conn,
        &tournament,
        &round,
    )?;

    let debate = debate_of_judge_in_round(&judge.id, &round.id, &mut *conn)?;
    let mut debate_repr = DebateRepr::try_fetch(&debate.id, &mut *conn)?;
    debate_repr
        .motions
        .retain(|_, motion| motion.published_at.is_some());
    if debate_repr.motions.is_empty() {
        return bad_request(maud! { div class="alert alert-warning" { "Ballot entry is unavailable until a motion has been published for this debate." } }.render());
    }

    let current_rounds = Round::current_rounds(&tournament_id, &mut *conn)
        .into_iter()
        .filter(|r| r.draw_status == "released_full")
        .collect();

    let existing_ballot = debate_repr
        .latest_ballots(&mut *conn)
        .into_iter()
        .find(|ballot| ballot.metadata.judge_id == judge.id);
    let existing_form = existing_ballot
        .as_ref()
        .map(|ballot| BallotForm::from_repr(ballot, &debate_repr, &tournament));
    let round_name = round.name.clone();

    let ballot_form = fields_of_single_ballot_form(
        &tournament,
        &round,
        &debate_repr,
        &judge.id,
        existing_form.as_ref(),
    );

    success(
        Page::new()
            .user_opt(user)
            .tournament(tournament.clone())
            .current_rounds(current_rounds)
            .body(maud! {
                div class="container py-5" style="max-width: 800px;" {
                    span class="badge bg-secondary" { "Restricted: Participant and tournament organisers" }
                    header class="mb-5" {
                        h1 class="display-4 fw-bold mb-3" { "Submit Ballot" }
                        span class="badge bg-light text-dark" {
                            "Round " (round_name)
                        }
                    }

                    form method="post" {
                        (ballot_form)

                        button type="submit" class="btn btn-dark btn-lg mt-4" {
                            "Submit Ballot"
                        }
                    }
                }
            })
            .render(),
    )
}

fn check_round_not_completed(
    tournament_id: &String,
    user: Option<User<true>>,
    conn: &mut impl LoadConnection<Backend = Sqlite>,
    tournament: &Tournament,
    round: &Round,
) -> Result<(), FailureResponse> {
    if round.completed || round.results_published_at.is_some() {
        let current_rounds = Round::current_rounds(tournament_id, conn)
            .into_iter()
            .filter(|r| r.draw_status == "released_full")
            .collect();
        return Err(bad_request(
            Page::new()
                .tournament(tournament.clone())
                .user_opt(user.clone())
                .current_rounds(current_rounds)
                .body(maud! {
                    ErrorAlert msg = "Error: this round has been completed. Ballots can no longer be submitted.";
                })
                .render(),
        )
        .unwrap_err());
    }
    Ok(())
}

fn check_round_released(
    tournament_id: &String,
    user: Option<User<true>>,
    conn: &mut impl LoadConnection<Backend = Sqlite>,
    tournament: &Tournament,
    round: &Round,
) -> Result<(), FailureResponse> {
    if round.draw_status != "released_full" {
        let current_rounds = Round::current_rounds(tournament_id, conn)
            .into_iter()
            .filter(|r| r.draw_status == "released_full")
            .collect();
        return Err(bad_request(
            Page::new()
                .tournament(tournament.clone())
                .user_opt(user)
                .current_rounds(current_rounds)
                .body(maud! {
                    ErrorAlert msg = "Error: draw not released.";
                })
                .render(),
        )
        .unwrap_err());
    }
    Ok(())
}

fn build_submit_ballot(
    form: BallotForm,
    conn: &mut impl LoadConnection<Backend = Sqlite>,
    tournament: &Tournament,
    round: &Round,
    debate_repr: &DebateRepr,
    participants: &TournamentParticipants,
    new_metadata: BallotMetadata,
    expected_version: i64,
    prior_version: i64,
    has_prior_ballot: bool,
) -> Result<BallotRepr, FailureResponse> {
    use crate::util_resp::bad_request_from_string;

    let mut builder = crate::tournaments::rounds::ballots::BallotBuilder::new(
        tournament,
        debate_repr,
        round,
        participants,
        new_metadata,
        expected_version,
        prior_version,
        has_prior_ballot,
        conn,
    )
    .map_err(bad_request_from_string)?;

    for (i, submitted_team) in form.teams.into_iter().enumerate() {
        let side = i % 2;
        let seq = i / 2;

        let mut speaker_builder = builder.team_speakers_builder();
        for speaker in submitted_team.speakers {
            speaker_builder = speaker_builder
                .add_speaker(&speaker.id, speaker.score)
                .map_err(bad_request_from_string)?;
        }

        let speakers =
            speaker_builder.build().map_err(bad_request_from_string)?;
        builder
            .add_team(side, seq, speakers, submitted_team.points)
            .map_err(bad_request_from_string)?;
    }

    builder.build().map_err(bad_request_from_string)
}

/// Receives ballots, validates them, and then appends them to the database.
///
// TODO: it would be nice to display the errors inline. However, this is more
// programming effort, so currently we collate a list of problems and then
// display a list of problems at the top of the page.
#[tracing::instrument(skip_all)]
pub async fn do_submit_ballot(
    Path((tournament_id, private_url, round_id)): Path<(
        String,
        String,
        String,
    )>,
    user: Option<User<true>>,
    mut conn: Conn<true>,
    QsForm(form): QsForm<BallotForm>,
) -> StandardResponse {
    let tournament = Tournament::fetch(&tournament_id, &mut *conn)?;
    let judge =
        Judge::of_private_url(&private_url, &tournament_id, &mut *conn)?;

    let round = Round::fetch(&tournament_id, &round_id, &mut *conn)?;

    check_round_released(
        &tournament_id,
        user.clone(),
        &mut *conn,
        &tournament,
        &round,
    )?;
    check_round_not_completed(
        &tournament_id,
        user.clone(),
        &mut *conn,
        &tournament,
        &round,
    )?;

    let debate = debate_of_judge_in_round(&judge.id, &round.id, &mut *conn)?;
    let mut debate_repr = DebateRepr::try_fetch(&debate.id, &mut *conn)?;
    debate_repr
        .motions
        .retain(|_, motion| motion.published_at.is_some());
    if debate_repr.motions.is_empty() {
        return bad_request(maud! { div class="alert alert-warning" { "Ballot entry is unavailable until a motion has been published for this debate." } }.render());
    }

    if !debate_repr.motions.contains_key(&form.motion_id) {
        return bad_request(maud! { div class="alert alert-danger" { "Choose a published motion for this debate." } }.render());
    }

    if form.snapshot_version != debate_repr.ballot_snapshot_version(&judge.id) {
        return bad_request(
            maud! { "The draw changed. Reload your ballot before submitting." }
                .render(),
        );
    }
    let prior = ballots::table
        .filter(ballots::tournament_id.eq(&tournament.id))
        .filter(ballots::judge_id.eq(&judge.id))
        .filter(ballots::debate_id.eq(&debate.id))
        .order_by(ballots::version.desc())
        .first::<BallotMetadata>(&mut *conn)
        .optional()
        .unwrap();

    if prior.is_some() {
        return bad_request(maud! { "A ballot already exists. Ask an organiser to correct it." }.render());
    }
    let expected_version = form.expected_version;
    let prior_version = prior.as_ref().map(|b| b.version).unwrap_or(0);
    let has_prior_ballot = prior.is_some();

    let participants = TournamentParticipants::load(&tournament.id, &mut *conn);

    let new_metadata = BallotMetadata {
        id: Uuid::now_v7().to_string(),
        tournament_id: tournament_id.clone(),
        debate_id: debate.id.clone(),
        judge_id: judge.id.clone(),
        submitted_at: Utc::now().naive_utc(),
        motion_id: form.motion_id.clone(),
        version: 0, // Set later by builder based on prior_version
        change: has_prior_ballot.then(|| "judge_resubmission".to_string()),
        editor_id: None,
    };

    let repr = build_submit_ballot(
        form.clone(),
        &mut *conn,
        &tournament,
        &round,
        &debate_repr,
        &participants,
        new_metadata,
        expected_version,
        prior_version,
        has_prior_ballot,
    );
    let repr = match repr {
        Ok(repr) => repr,
        Err(FailureResponse::BadRequest(_)) => {
            let fields = fields_of_single_ballot_form(
                &tournament,
                &round,
                &debate_repr,
                &judge.id,
                Some(&form),
            );
            return bad_request(Page::new().user_opt(user).tournament(tournament.clone())
                .body(maud! { div class="container py-4" {
                    h1 { "Submit ballot" }
                    div class="alert alert-danger" { "The ballot is invalid or has changed. Check the scores, speakers, points, and version, then retry." }
                    form method="post" { (fields) button type="submit" { "Submit ballot" } }
                } }).render());
        }
        Err(error) => return Err(error),
    };

    repr.insert(&mut *conn);

    // Refresh debate repr so we pick up the newly inserted ballot
    let debate_repr = DebateRepr::try_fetch(&debate.id, &mut *conn)?;
    update_debate_status(&debate_repr, &tournament, &round, &mut *conn);

    see_other_ok(Redirect::to(&format!(
        "/tournaments/{}/privateurls/{}",
        tournament_id, private_url
    )))
}

fn debate_of_judge_in_round(
    judge_id: &str,
    round_id: &str,
    conn: &mut impl LoadConnection<Backend = Sqlite>,
) -> Result<Debate, FailureResponse> {
    match debates::table
        .inner_join(rounds::table.on(rounds::id.eq(debates::round_id)))
        .filter(rounds::id.eq(round_id))
        .filter(rounds::draw_status.eq("released_full"))
        .filter(diesel::dsl::exists(
            judges_of_debate::table
                .filter(judges_of_debate::judge_id.eq(judge_id))
                .filter(judges_of_debate::status.ne("T"))
                .filter(judges_of_debate::debate_id.eq(debates::id)),
        ))
        .select(debates::all_columns)
        .first::<Debate>(conn)
        .optional()
        .unwrap()
    {
        Some(debate) => Ok(debate),
        None => err_not_found().map(|_| unreachable!()),
    }
}
