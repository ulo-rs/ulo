use std::collections::VecDeque;

use anyhow::{Result, bail};

use super::{Answers, MESSAGES, Subject, confirm, unattended, words};
use crate::commands::compose::{Capability, Catalog, Question};

/// One reply to one question, naming the choices by their text.
pub(in crate::commands) enum Reply {
    Take(Vec<String>),
    One(String),
    Yes(bool),
    Cancel,
}

pub(in crate::commands) fn take(choices: &[&str]) -> Reply {
    Reply::Take(choices.iter().map(|choice| (*choice).to_owned()).collect())
}

pub(in crate::commands) fn one(choice: &str) -> Reply {
    Reply::One(choice.to_owned())
}

/// Replies in order, and keeps what was asked with the choices offered.
#[derive(Default)]
pub(in crate::commands) struct Script {
    replies: VecDeque<Reply>,
    pub(in crate::commands) asked: Vec<(String, Vec<String>)>,
    pub(in crate::commands) checked: Vec<bool>,
}

impl Script {
    pub(in crate::commands) fn new(replies: impl IntoIterator<Item = Reply>) -> Script {
        Script { replies: replies.into_iter().collect(), ..Script::default() }
    }

    fn next(&mut self, question: &str, choices: &[&str]) -> Result<Reply> {
        self.asked.push((question.to_owned(), choices.iter().map(|choice| (*choice).to_owned()).collect()));
        match self.replies.pop_front() {
            Some(Reply::Cancel) => bail!("cancelled at `{question}`"),
            Some(reply) => Ok(reply),
            None => bail!("`{question}` was not expected, over {choices:?}"),
        }
    }
}

fn position(question: &str, choices: &[&str], wanted: &str) -> Result<usize> {
    match choices.iter().position(|choice| choice.trim_end_matches(" (recommended)") == wanted) {
        Some(at) => Ok(at),
        None => bail!("`{question}` offers no `{wanted}`: {choices:?}"),
    }
}

impl Answers for Script {
    fn any_of(&mut self, question: &str, choices: &[&str], checked: &[bool]) -> Result<Vec<usize>> {
        assert_eq!(choices.len(), checked.len(), "{question}");
        self.checked = checked.to_vec();
        let Reply::Take(wanted) = self.next(question, choices)? else { bail!("`{question}` takes several choices") };
        let mut taken = wanted.iter().map(|wanted| position(question, choices, wanted)).collect::<Result<Vec<_>>>()?;
        taken.sort();
        Ok(taken)
    }

    fn one_of(&mut self, question: &str, choices: &[&str]) -> Result<usize> {
        let Reply::One(wanted) = self.next(question, choices)? else { bail!("`{question}` takes one choice") };
        position(question, choices, &wanted)
    }

    fn yes(&mut self, question: &str) -> Result<bool> {
        let Reply::Yes(yes) = self.next(question, &[])? else { bail!("`{question}` takes yes or no") };
        Ok(yes)
    }
}

fn catalog() -> Catalog {
    Catalog::read().expect("a catalog")
}

fn all(catalog: &Catalog) -> Vec<&Capability> {
    catalog.capabilities.iter().collect()
}

fn asked(offered: &[&Capability], subject: Subject<'_>, replies: impl IntoIterator<Item = Reply>) -> (Vec<String>, Script) {
    let mut script = Script::new(replies);
    let words = words(offered, subject, &mut script).unwrap_or_else(|error| panic!("{error}"));
    assert!(script.replies.is_empty(), "replies were left over: {:?}", script.asked);
    (words, script)
}

fn questions(script: &Script) -> Vec<&str> {
    script.asked.iter().map(|(question, _)| question.as_str()).collect()
}

#[test]
fn a_project_that_answers_requests_and_messages_over_a_database() {
    let catalog = catalog();
    let replies = [
        take(&["HTTP requests", MESSAGES]),
        one("NATS"),
        one("Receive"),
        one("PostgreSQL"),
        one("SQLx"),
    ];
    let (words, script) = asked(&all(&catalog), Subject::New("shop"), replies);
    assert_eq!(words, ["http", "nats", "postgres"]);
    assert_eq!(
        questions(&script),
        [
            "What will shop answer?",
            "Which message system?",
            "Will shop receive messages, send them, or both?",
            "Database?",
            "Which library?",
        ]
    );
    assert_eq!(script.asked[0].1[..4], ["HTTP requests", "WebSocket connections", "gRPC calls", "GraphQL queries"]);
    assert_eq!(script.checked, [true, false, false, false, false], "HTTP alone starts taken");
    assert_eq!(script.asked[3].1, ["None", "PostgreSQL", "MySQL", "SQLite", "MongoDB", "Redis"]);
    assert_eq!(script.asked[4].1, ["SQLx (recommended)", "SeaORM", "Diesel"]);
}

#[test]
fn nothing_taken_asks_no_more_and_names_nothing() {
    let catalog = catalog();
    let (words, script) = asked(&all(&catalog), Subject::New("shop"), [take(&[]), one("None")]);
    assert_eq!(words, Vec::<String>::new());
    assert_eq!(questions(&script), ["What will shop answer?", "Database?"]);
}

#[test]
fn a_database_one_crate_reaches_asks_for_no_library() {
    let catalog = catalog();
    let (words, _) = asked(&all(&catalog), Subject::New("shop"), [take(&[]), one("MongoDB")]);
    assert_eq!(words, ["mongo"]);
}

#[test]
fn both_directions_name_the_server_and_the_client() {
    let catalog = catalog();
    let replies = [take(&[MESSAGES]), one("Kafka"), one("Both"), one("None")];
    assert_eq!(asked(&all(&catalog), Subject::New("shop"), replies).0, ["kafka", "kafka-client"]);
}

/// Every capability is a choice of some question, and taking it names it. A capability whose `ask`
/// no question reads, or shares with another, fails here.
#[test]
fn every_capability_of_the_catalog_can_be_chosen() {
    let catalog = catalog();
    for capability in &catalog.capabilities {
        let label = capability.ask.label.as_str();
        let mut replies = match capability.ask.question {
            Question::Answers => vec![take(&[label]), one("None")],
            Question::Receive => vec![take(&[MESSAGES]), one(label), one("Receive"), one("None")],
            Question::Send => vec![take(&[MESSAGES]), one(label), one("Send"), one("None")],
            Question::Database => vec![take(&[]), one(label)],
        };
        let reached = catalog
            .capabilities
            .iter()
            .filter(|other| other.ask.question == Question::Database && other.ask.label == label)
            .count();
        if capability.ask.question == Question::Database && reached > 1 {
            replies.push(one(capability.ask.library.as_deref().expect("a library")));
        }
        let (words, _) = asked(&all(&catalog), Subject::New("shop"), replies);
        assert_eq!(words, [capability.word()], "{}", capability.id);
        assert_eq!(catalog.resolve(&words).expect("a word"), [capability.id.as_str()]);
    }
}

#[test]
fn what_is_not_offered_is_not_asked_about() {
    let catalog = catalog();
    let offered: Vec<&Capability> = catalog
        .capabilities
        .iter()
        .filter(|capability| ["ws", "rpc-nats-client", "mongodb"].contains(&capability.id.as_str()))
        .collect();
    let replies = [take(&[MESSAGES]), one("NATS"), one("MongoDB")];
    let (words, script) = asked(&offered, Subject::Existing, replies);
    assert_eq!(words, ["nats-client", "mongo"]);
    // One direction is left, so it is not asked.
    assert_eq!(questions(&script), ["What else will it answer?", "Which message system will it send to?", "Database?"]);
    assert_eq!(script.asked[0].1, ["WebSocket connections", MESSAGES]);
    assert_eq!(script.checked, [false, false]);
    assert_eq!(script.asked[2].1, ["None", "MongoDB"]);
}

#[test]
fn a_question_with_no_choice_is_not_asked() {
    let catalog = catalog();
    let offered: Vec<&Capability> = catalog.capabilities.iter().filter(|capability| capability.id == "redis-store").collect();
    let (words, script) = asked(&offered, Subject::Existing, [one("Redis")]);
    assert_eq!(words, ["redis-store"]);
    assert_eq!(questions(&script), ["Database?"]);
}

#[test]
fn a_question_left_unanswered_ends_the_questions() {
    let catalog = catalog();
    let mut script = Script::new([take(&[MESSAGES]), Reply::Cancel]);
    let error = words(&all(&catalog), Subject::New("shop"), &mut script).expect_err("cancelled");
    assert!(error.to_string().contains("Which message system?"), "{error}");
}

#[test]
fn a_build_is_not_asked() {
    assert!(unattended(Some("true")) && unattended(Some("1")));
    assert!(!unattended(None) && !unattended(Some("")) && !unattended(Some("false")) && !unattended(Some("0")));
}

#[test]
fn only_a_yes_confirms() {
    assert!(confirm(&mut Script::new([Reply::Yes(true)]), "Create it?").is_ok());
    let error = confirm(&mut Script::new([Reply::Yes(false)]), "Create it?").expect_err("declined");
    assert_eq!(error.to_string(), "Nothing was written.");
}
