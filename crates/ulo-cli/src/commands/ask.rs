//! The questions `ulo new` and `ulo add` ask when nothing is named and a person is there to answer.
//!
//! The choices are the capabilities of `catalog.toml`, each offered where its `ask` says, and the
//! answers are the words the command line takes. [`Answers`] is what the questions are put to:
//! [`Terminal`] in the command, a script in the tests.

use std::io::IsTerminal;

use anyhow::{Result, anyhow, bail};
use dialoguer::console::Term;
use dialoguer::theme::SimpleTheme;
use dialoguer::{Confirm, MultiSelect, Select};

use super::compose::{Ask, Capability, Question};

/// What is said when a question is left with Esc or Ctrl-C.
const CANCELLED: &str = "Cancelled. Nothing was written.";

/// The first question's choice that leads to the two about messages.
const MESSAGES: &str = "Messages (NATS, Kafka, RabbitMQ, ...)";

/// Whether there is a person to ask: stdin and stdout are both terminals, and `CI` does not say
/// that the terminal is a build's.
pub fn terminal() -> bool {
    !unattended(std::env::var("CI").ok().as_deref()) && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Whether the variable `CI` holds `ci` in a build, which may have a terminal and nobody at it.
fn unattended(ci: Option<&str>) -> bool {
    ci.is_some_and(|ci| !matches!(ci, "" | "0" | "false"))
}

/// Who the questions are put to. Each method fails when the question is left unanswered.
pub(super) trait Answers {
    /// The positions of the choices taken, out of `choices`, of which `checked` start taken.
    fn any_of(&mut self, question: &str, choices: &[&str], checked: &[bool]) -> Result<Vec<usize>>;
    /// The position of the one choice taken; the first is the default.
    fn one_of(&mut self, question: &str, choices: &[&str]) -> Result<usize>;
    /// Yes or no; yes is the default.
    fn yes(&mut self, question: &str) -> Result<bool>;
}

/// The person at the terminal, asked on stdout.
pub(super) struct Terminal;

impl Terminal {
    /// Ready to ask. From here on the process is not ended by Ctrl-C.
    pub(super) fn open() -> Result<Terminal> {
        // A prompt hides the cursor, and reads Ctrl-C as a byte that it answers by raising SIGINT.
        // With a handler installed the signal does not end the process there, the read fails, and
        // the cursor is shown again on the way out.
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            drop(signal(SignalKind::interrupt())?);
        }
        // Windows delivers Ctrl-C as a console event, and the pending read does not return for it.
        #[cfg(windows)]
        {
            let mut interrupt = tokio::signal::windows::ctrl_c()?;
            tokio::spawn(async move {
                interrupt.recv().await;
                let _ = Term::stdout().show_cursor();
                eprintln!("\n{CANCELLED}");
                std::process::exit(1);
            });
        }
        Ok(Terminal)
    }

    fn answered<T>(asked: dialoguer::Result<Option<T>>) -> Result<T> {
        let failure = match asked {
            Ok(Some(answer)) => return Ok(answer),
            Ok(None) => anyhow!(CANCELLED),
            Err(dialoguer::Error::IO(error)) if error.kind() == std::io::ErrorKind::Interrupted => {
                // The prompt's line is still open.
                println!();
                anyhow!(CANCELLED)
            }
            Err(error) => anyhow!("The question could not be asked, so nothing was written: {error}"),
        };
        // A prompt that fails returns with the cursor still hidden.
        let _ = Term::stdout().show_cursor();
        Err(failure)
    }
}

impl Answers for Terminal {
    fn any_of(&mut self, question: &str, choices: &[&str], checked: &[bool]) -> Result<Vec<usize>> {
        let prompt = format!("{question}  (space to select, Enter to accept)");
        let asked = MultiSelect::with_theme(&SimpleTheme)
            .with_prompt(prompt)
            .items(choices)
            .defaults(checked)
            .interact_on_opt(&Term::stdout());
        Terminal::answered(asked)
    }

    fn one_of(&mut self, question: &str, choices: &[&str]) -> Result<usize> {
        let asked = Select::with_theme(&SimpleTheme)
            .with_prompt(question)
            .items(choices)
            .default(0)
            // `Select` leaves no trace of the answer unless told to.
            .report(true)
            .interact_on_opt(&Term::stdout());
        Terminal::answered(asked)
    }

    fn yes(&mut self, question: &str) -> Result<bool> {
        let asked = Confirm::with_theme(&SimpleTheme).with_prompt(question).default(true).interact_on_opt(&Term::stdout());
        Terminal::answered(asked)
    }
}

/// Each of `items` once, in the order it first appears.
fn distinct<'a>(items: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut found: Vec<&str> = Vec::new();
    for item in items {
        if !found.contains(&item) {
            found.push(item);
        }
    }
    found
}

/// How the questions are worded for a new project, or for one that exists.
pub(super) enum Subject<'a> {
    New(&'a str),
    Existing,
}

/// The words that name what is chosen among `offered`, which are in the catalog's order, and come
/// back in it. Empty when nothing is chosen. A question with no choice is not asked.
pub(super) fn words(offered: &[&Capability], subject: Subject<'_>, answers: &mut dyn Answers) -> Result<Vec<String>> {
    let of = |question: Question| {
        offered.iter().copied().filter(move |capability| capability.ask.question == question)
    };
    let labelled = |question: Question, label: &str| of(question).find(|capability| capability.ask.label == label);
    let mut chosen: Vec<&str> = Vec::new();

    let mut kinds: Vec<&str> = of(Question::Answers).map(|capability| capability.ask.label.as_str()).collect();
    let systems = distinct(
        offered
            .iter()
            .filter(|capability| matches!(capability.ask.question, Question::Receive | Question::Send))
            .map(|capability| capability.ask.label.as_str()),
    );
    if !systems.is_empty() {
        kinds.push(MESSAGES);
    }
    let mut messages = false;
    if !kinds.is_empty() {
        let (question, checked) = match subject {
            // What a project holds when nothing is named.
            Subject::New(name) => {
                let default = of(Question::Answers).map(|capability| capability.id == super::compose::DEFAULT);
                let checked: Vec<bool> = default.chain((!systems.is_empty()).then_some(false)).collect();
                (format!("What will {name} answer?"), checked)
            }
            Subject::Existing => ("What else will it answer?".to_owned(), vec![false; kinds.len()]),
        };
        for at in answers.any_of(&question, &kinds, &checked)? {
            match of(Question::Answers).nth(at) {
                Some(capability) => chosen.push(&capability.id),
                None => messages = true,
            }
        }
    }

    if messages {
        // With one direction left, as in a project that has a server, the next question is not asked
        // and this one says which it is.
        let question = match (of(Question::Receive).next(), of(Question::Send).next()) {
            (Some(_), None) => "Which message system will it receive from?",
            (None, Some(_)) => "Which message system will it send to?",
            _ => "Which message system?",
        };
        let system = systems[answers.one_of(question, &systems)?];
        let directions: Vec<(&str, Vec<&Capability>)> = {
            let receive = labelled(Question::Receive, system);
            let send = labelled(Question::Send, system);
            [
                ("Receive", receive.map(|receive| vec![receive])),
                ("Send", send.map(|send| vec![send])),
                ("Both", receive.zip(send).map(|(receive, send)| vec![receive, send])),
            ]
            .into_iter()
            .filter_map(|(label, taken)| Some((label, taken?)))
            .collect()
        };
        let at = match directions.len() {
            1 => 0,
            _ => {
                let name = match subject {
                    Subject::New(name) => name,
                    Subject::Existing => "it",
                };
                let labels: Vec<&str> = directions.iter().map(|(label, _)| *label).collect();
                answers.one_of(&format!("Will {name} receive messages, send them, or both?"), &labels)?
            }
        };
        chosen.extend(directions[at].1.iter().map(|capability| capability.id.as_str()));
    }

    let databases = distinct(of(Question::Database).map(|capability| capability.ask.label.as_str()));
    if !databases.is_empty() {
        let choices: Vec<&str> = std::iter::once("None").chain(databases.iter().copied()).collect();
        let at = answers.one_of("Database?", &choices)?;
        if at > 0 {
            let reached: Vec<&Capability> = of(Question::Database).filter(|c| c.ask.label == choices[at]).collect();
            let at = match reached.len() {
                1 => 0,
                _ => {
                    let libraries: Vec<String> = reached
                        .iter()
                        .enumerate()
                        .map(|(at, capability)| {
                            let Ask { label, library, .. } = &capability.ask;
                            let library = library.as_deref().unwrap_or(label);
                            if at == 0 { format!("{library} (recommended)") } else { library.to_owned() }
                        })
                        .collect();
                    let libraries: Vec<&str> = libraries.iter().map(String::as_str).collect();
                    answers.one_of("Which library?", &libraries)?
                }
            };
            chosen.push(&reached[at].id);
        }
    }

    Ok(offered
        .iter()
        .filter(|capability| chosen.contains(&capability.id.as_str()))
        .map(|capability| capability.word().to_owned())
        .collect())
}

/// Fails, saying nothing was written, unless the answer to `question` is yes.
pub(super) fn confirm(answers: &mut dyn Answers, question: &str) -> Result<()> {
    if !answers.yes(question)? {
        bail!("Nothing was written.");
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
