use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use super::estimate::{message_tokens, messages_tokens, Prefix};
use super::flatten;
use super::limits::Limits;
use crate::agent::entries;
use crate::agent::history::{Author, History, Message, UserPart};
use crate::agent::injection::{block_close, block_open, escape_block_body, framed_block};
use crate::agent::Turn;

const SUMMARY_KIND: &str = "summary";

const ASK_KIND: &str = "summarize";

pub(super) const SYSTEM: &str = "You write a checkpoint of a conversation between a user and a \
     coding agent. Another model continues the work from the checkpoint alone. Do not continue \
     the conversation and do not answer anything in it; output only the checkpoint.";

pub(super) const INITIAL: &str = "Write a checkpoint of the conversation above.";

pub(super) const UPDATE: &str = "The conversation above continues the one summarized in \
     <previous-summary>. Merge both into one checkpoint: keep what still holds, add the new \
     progress and decisions, move finished work to done, and drop what no longer matters.";

const IN_PLACE: &str = "Stop working: do not answer the user and do not call a tool. Write a \
     checkpoint of the conversation above instead. It replaces that conversation, so the work \
     must be able to go on from it and the messages after it alone.";

const IN_PLACE_UPDATE: &str = " The conversation opens with an earlier checkpoint: merge it in, \
     keeping what still holds and every value under Critical context word for word.";

pub(super) const FORMAT: &str = "\n\nUse exactly these sections:\n\n\
     ## Goal\nWhat the user wants done.\n\n\
     ## Constraints\nWhat the user asked for or ruled out, or (none).\n\n\
     ## Progress\nWhat is done, in progress, and blocked.\n\n\
     ## Key decisions\nEach decision and why.\n\n\
     ## Next steps\nWhat comes next, in order.\n\n\
     ## Critical context\nEvery exact value the work may still need, copied character for \
     character: names, paths, numbers, commands, errors. Never guess one.\n\n\
     Give a file's path, not its contents: a file can be read again. Keep each section short, \
     except Critical context.";

const LEAD: &str = "The conversation before this point was compacted into this checkpoint.";

const FILES_READ: &str = "## Files read";

const FILES_MODIFIED: &str = "## Files modified";

const TRACKED_ARGUMENT: &str = "path";

const READS: &[&str] = &["read"];

const MODIFIES: &[&str] = &["edit", "write"];

const LISTED: &str = "- ";

pub(super) fn within(tokens: u64) -> String {
    format!("\n\nKeep it under {tokens} tokens: a longer checkpoint is cut off and discarded.")
}

fn in_place_ask(kept: &[Arc<Message>], update: bool, limits: Limits, prefix: u64) -> Option<Ask> {
    let update = if update { IN_PLACE_UPDATE } else { "" };
    let ask = |max_tokens: u64| {
        let instruction = format!("{IN_PLACE}{update}{FORMAT}{}", within(max_tokens));
        Message::note(framed_block(ASK_KIND, &instruction))
    };
    let asked = message_tokens(&ask(limits.summary_tokens()));
    let sent = prefix.saturating_add(messages_tokens(kept)).saturating_add(asked);
    let max_tokens = limits.summary_tokens().min(limits.output_room(sent));
    let mut messages = kept.to_vec();
    messages.push(Arc::new(ask(max_tokens)));
    (max_tokens > 0).then_some(Ask::InPlace { messages, max_tokens })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Files {
    read: BTreeSet<String>,
    modified: BTreeSet<String>,
}

impl Files {
    fn tracked(mut self, messages: &[Arc<Message>]) -> Self {
        let mut calls: HashMap<String, (String, String)> = HashMap::new();
        for message in messages {
            match &**message {
                Message::Reply(reply) => {
                    for call in reply.calls() {
                        let path = call.arguments.get(TRACKED_ARGUMENT).and_then(|v| v.as_str());
                        if let Some(path) = path {
                            calls.insert(call.id, (call.name, path.to_owned()));
                        }
                    }
                }
                Message::User(user) => {
                    for part in &user.parts {
                        let UserPart::Result { call_id, is_error: false, .. } = part else {
                            continue;
                        };
                        let Some((name, path)) = calls.remove(call_id) else { continue };
                        if READS.contains(&name.as_str()) {
                            self.read.insert(path);
                        } else if MODIFIES.contains(&name.as_str()) {
                            self.modified.insert(path);
                        }
                    }
                }
            }
        }
        self
    }

    fn sections(&self) -> String {
        let read: Vec<&String> = self.read.difference(&self.modified).collect();
        let modified: Vec<&String> = self.modified.iter().collect();
        let mut text = String::new();
        for (heading, paths) in [(FILES_READ, read), (FILES_MODIFIED, modified)] {
            if paths.is_empty() {
                continue;
            }
            text.push_str("\n\n");
            text.push_str(heading);
            for path in paths {
                text.push('\n');
                text.push_str(LISTED);
                text.push_str(path);
            }
        }
        text
    }

    fn listed(body: &str) -> Self {
        let mut files = Self::default();
        let mut into: Option<&mut BTreeSet<String>> = None;
        for line in body.lines() {
            if line == FILES_READ {
                into = Some(&mut files.read);
            } else if line == FILES_MODIFIED {
                into = Some(&mut files.modified);
            } else if let (Some(set), Some(path)) = (into.as_mut(), line.strip_prefix(LISTED)) {
                set.insert(path.to_owned());
            } else {
                into = None;
            }
        }
        files
    }
}

fn checkpoint_of(text: &str) -> &str {
    let starts = [FILES_READ, FILES_MODIFIED].iter().filter_map(|heading| {
        if text.starts_with(heading) {
            return Some(0);
        }
        text.find(&format!("\n{heading}"))
    });
    let end = starts.min().unwrap_or(text.len());
    text[..end].trim()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Previous {
    pub(super) checkpoint: String,
    files: Files,
}

pub(super) fn previous(messages: &[Arc<Message>]) -> Option<Previous> {
    let Message::User(user) = &**messages.first()? else { return None };
    let [UserPart::Text(text), ..] = user.parts.as_slice() else { return None };
    let body = text
        .strip_prefix(&format!("{}\n", block_open(SUMMARY_KIND)))?
        .strip_suffix(&format!("\n{}", block_close(SUMMARY_KIND)))?;
    let rest = body.strip_prefix(LEAD).unwrap_or(body);
    Some(Previous { checkpoint: checkpoint_of(rest).to_owned(), files: Files::listed(rest) })
}

fn summary_note(checkpoint: &str, files: &Files) -> Message {
    let body = format!("{LEAD}\n\n{}{}", checkpoint_of(checkpoint), files.sections());
    Message::note(framed_block(SUMMARY_KIND, &escape_block_body(&body)))
}

pub(super) fn cut(
    messages: &[Arc<Message>],
    from: usize,
    keep: u64,
    forced: bool,
) -> Option<usize> {
    let mut kept = 0;
    let mut newest = None;
    for (at, message) in messages.iter().enumerate().skip(from + 1).rev() {
        kept += message_tokens(message);
        if !starts_a_tail(message) {
            continue;
        }
        newest.get_or_insert(at);
        if kept >= keep {
            return Some(at);
        }
    }
    newest.filter(|_| forced)
}

fn is_request(message: &Message) -> bool {
    match message {
        Message::User(user) => user.author == Author::User && starts_a_tail(message),
        Message::Reply(_) => false,
    }
}

fn carried_request(messages: &[Arc<Message>], keep_from: usize, limits: Limits) -> Option<usize> {
    let latest = messages.iter().rposition(|message| is_request(message))?;
    let fits = message_tokens(&messages[latest]) <= limits.keep_recent();
    (latest < keep_from && fits).then_some(latest)
}

fn starts_a_tail(message: &Message) -> bool {
    match message {
        Message::User(user) => {
            !user.parts.iter().any(|part| matches!(part, UserPart::Result { .. }))
        }
        Message::Reply(_) => true,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ask {
    InPlace { messages: Vec<Arc<Message>>, max_tokens: u64 },
    Separate { system: &'static str, prompt: String, max_tokens: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Summary {
    pub(crate) ask: Ask,
    pub(super) keep_from: usize,
    pub(super) files: Files,
    carried: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Refused {
    #[error("the summary hit the output limit")]
    Truncated,
    #[error("the model called a tool instead of writing the summary")]
    CalledTool,
    #[error("the model returned no summary")]
    Empty,
    #[error("{0}")]
    Failed(String),
    #[error("the summary request got no answer")]
    Unanswered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Applied {
    pub(crate) removed: usize,
    pub(crate) checkpoint: String,
}

pub(super) fn accepted(turn: &Turn) -> Result<String, Refused> {
    if turn.truncated() {
        return Err(Refused::Truncated);
    }
    if !turn.tool_uses().is_empty() || !turn.cut_calls.is_empty() {
        return Err(Refused::CalledTool);
    }
    if let Some(failure) = turn.failure() {
        return Err(Refused::Failed(failure));
    }
    let text = turn.reply.text();
    match text.trim() {
        "" => Err(Refused::Empty),
        text => Ok(text.to_owned()),
    }
}

impl Summary {
    pub(super) fn in_place(
        messages: &[Arc<Message>],
        limits: Limits,
        prefix: &Prefix,
    ) -> Option<Self> {
        Self::asked(messages, limits, Some(prefix))
    }

    pub(super) fn after_overflow(messages: &[Arc<Message>], limits: Limits) -> Option<Self> {
        Self::asked(messages, limits, None)
    }

    fn asked(messages: &[Arc<Message>], limits: Limits, in_place: Option<&Prefix>) -> Option<Self> {
        let previous = previous(messages);
        let latest = messages.iter().rposition(|message| is_request(message));
        let carried_again = in_place.is_some() && previous.is_some() && latest == Some(1);
        let from = usize::from(previous.is_some()) + usize::from(carried_again);
        let keep_from = cut(messages, from, limits.keep_recent(), in_place.is_none())?;
        let older = &messages[from..keep_from];
        if in_place.is_some() && messages_tokens(older) < limits.keep_recent() {
            return None;
        }
        let ask = match in_place {
            None => {
                let checkpoint = previous.as_ref().map(|previous| previous.checkpoint.as_str());
                flatten::overflow_ask(older, checkpoint, limits)
            }
            Some(prefix) => {
                let kept = &messages[..keep_from];
                in_place_ask(kept, previous.is_some(), limits, prefix.tokens)?
            }
        };
        let files = previous.map(|previous| previous.files).unwrap_or_default();
        let carried = carried_request(messages, keep_from, limits);
        Some(Self { ask, keep_from, files: files.tracked(older), carried })
    }

    pub(super) fn apply(self, history: &mut History, checkpoint: String) -> Applied {
        let mut note = summary_note(&checkpoint, &self.files);
        let replaced = &history.messages()[..self.keep_from.min(history.len())];
        let carried = self.carried.and_then(|at| replaced.get(at)).cloned();
        let cwd = match carried.as_deref().and_then(entries::cwd_frame_in) {
            Some(_) => None,
            None => replaced.iter().find_map(|message| entries::cwd_frame_in(message)),
        };
        if let (Message::User(user), Some(cwd)) = (&mut note, cwd) {
            user.parts.push(cwd.clone());
        }
        let kept = usize::from(carried.is_some());
        let with = std::iter::once(Arc::new(note)).chain(carried).collect();
        history.splice(0..self.keep_from, with);
        Applied { removed: self.keep_from - kept, checkpoint }
    }
}
