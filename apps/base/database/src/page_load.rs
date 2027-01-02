//! What one page load remembers: answers to access questions, the settings it
//! read, and the owner reads a page repeats (a tenant's primary company,
//! active custom-field definitions, label overrides), until the load ends. A
//! page asks whether the same person may open the same thing, or what a
//! setting says, dozens of times, and every answer is a trip to the database.
//!
//! The host marks a load ([`during`]): opening a page, or a live page drawing
//! itself again. What a live page draws around an action is a load of its own
//! ([`redraw`]), begun before or after the action and never around it. Nothing
//! else is one, so an action, a save, an agent call and a job always ask the
//! database. The answers live in the load's task, so they
//! cannot reach another request or outlast this one. Which access questions are
//! kept, and under what identity, is Tenancy's (`Scope::remembered`); which
//! saved values and repeated reads are kept, and under what key, is each
//! owner's (`bilibi-settings`, `bilibi-locale`, `bilibi-company`,
//! `bilibi-custom-fields`, `bilibi-labels`). This module only says when an
//! answer may be reused.
//!
//! A write inside a load ends what came before it. [`page_write::note`], which
//! every way to write already calls, forgets the answers, and none is given or
//! kept until the write is over: a `MutationTransaction` asks afresh from its
//! first statement to its last, and so does a transaction on `Db::get_mut`
//! until the unit is next asked for its connection to read. That cannot happen
//! while the transaction is open, because it borrows the unit exclusively.
//!
//! [`page_write::note`]: crate::page_write::note
use std::{
    any::{Any, TypeId},
    collections::HashMap,
    future::Future,
    hash::Hash,
    sync::{Arc, Mutex, MutexGuard},
};

tokio::task_local! {
    static LOAD: Option<Arc<Load>>;
}

/// How the task last took its unit's connection.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Use {
    /// `Db::get`: each statement stands on its own.
    Shared,
    /// `Db::get_mut_to_read`: maybe inside a transaction that only reads,
    /// which may still be rolled back.
    ReadTransaction,
    /// `Db::get_mut`, or anything else that may write.
    Write,
}

/// One task's part in a load. Child tasks (`Db::parallel`) share the answers
/// and have their own connection, so each knows its own use of it.
pub(crate) struct Load {
    answers: Arc<Mutex<Answers>>,
    task: Mutex<Task>,
}
struct Task {
    used: Use,
    /// Open `MutationTransaction`s.
    writing: usize,
}
/// Answers by question type, each a `HashMap<Question, Answer>`.
#[derive(Default)]
struct Answers {
    /// Raised whenever the answers are forgotten, so one asked for before a
    /// write and received after it is not kept.
    turn: u64,
    kept: HashMap<TypeId, Box<dyn Any + Send>>,
}
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
impl Load {
    fn new(answers: Arc<Mutex<Answers>>) -> Arc<Self> {
        Arc::new(Self {
            answers,
            task: Mutex::new(Task {
                used: Use::Shared,
                writing: 0,
            }),
        })
    }
    fn forget(&self) {
        let mut answers = lock(&self.answers);
        answers.turn += 1;
        answers.kept.clear();
    }
    /// How the connection is used now, `None` while this task may be writing.
    fn reading(&self) -> Option<Use> {
        let task = lock(&self.task);
        (task.writing == 0 && task.used != Use::Write).then_some(task.used)
    }
}
fn current() -> Option<Arc<Load>> {
    LOAD.try_with(Clone::clone).ok().flatten()
}

/// Runs one page load, or work that is not one when `load` is false. For the
/// web host, around everything one page load does and nothing more.
///
/// A plain function that boxes `work`: a whole page is too much for an
/// unoptimised build to hold on the worker stack (#965).
pub fn during<F: Future>(load: bool, work: F) -> impl Future<Output = F::Output> {
    LOAD.scope(load.then(|| Load::new(Arc::default())), Box::pin(work))
}

/// Runs one drawing of a live page: part of the load it is in, or else a load
/// of its own that ends with it. For what is drawn before or after a person's
/// action. Never wrap the action: its checks must ask the database, and an
/// answer kept before it must not outlive it.
pub fn redraw<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let load = current().unwrap_or_else(|| Load::new(Arc::default()));
    LOAD.scope(Some(load), Box::pin(work))
}

/// The load a child task continues, with its own connection.
pub(crate) fn share() -> Option<Arc<Load>> {
    current().map(|load| Load::new(load.answers.clone()))
}
/// Runs a child task's `work` in its parent's load.
pub(crate) fn shared_by<F: Future>(
    load: Option<Arc<Load>>,
    work: F,
) -> impl Future<Output = F::Output> {
    LOAD.scope(load, work)
}
/// The unit's connection was asked for to read, so no transaction of the unit
/// is open but the one `transaction` announces.
pub(crate) fn read(transaction: bool) {
    if let Some(load) = current() {
        lock(&load.task).used = if transaction {
            Use::ReadTransaction
        } else {
            Use::Shared
        };
    }
}
/// Something may write now.
pub(crate) fn write() {
    if let Some(load) = current() {
        lock(&load.task).used = Use::Write;
        load.forget();
    }
}
/// Held by a `MutationTransaction` for as long as it is open.
pub(crate) struct Writing(Option<Arc<Load>>);
impl Writing {
    pub(crate) fn begin() -> Self {
        let load = current();
        if let Some(load) = &load {
            lock(&load.task).writing += 1;
            load.forget();
        }
        Self(load)
    }
}
impl Drop for Writing {
    fn drop(&mut self) {
        if let Some(load) = &self.0 {
            lock(&load.task).writing -= 1;
            // Another task of the load may have asked before the commit.
            load.forget();
        }
    }
}

/// For `bilibi-tenancy`, which decides what an answer about access depends on,
/// for `bilibi-settings` (saved values and company values), `bilibi-locale`
/// (the region inferred from them), and for the owners of repeated reads:
/// `bilibi-company` (the tenant's primary company), `bilibi-custom-fields`
/// (active definitions) and `bilibi-labels` (label overrides). Each key names
/// everything its read depends on, and a write forgets every kept answer.
#[doc(hidden)]
pub mod answers {
    use super::{current, lock, Hash, HashMap, Load, TypeId, Use};
    use crate::Result;
    use std::{future::Future, sync::Arc};

    fn kept<Q, A>(load: &Load, question: &Q) -> Option<A>
    where
        Q: Eq + Hash + Send + 'static,
        A: Clone + Send + 'static,
    {
        lock(&load.answers)
            .kept
            .get(&TypeId::of::<(Q, A)>())?
            .downcast_ref::<HashMap<Q, A>>()?
            .get(question)
            .cloned()
    }
    fn keep<Q, A>(load: &Load, turn: u64, question: Q, answer: A)
    where
        Q: Eq + Hash + Send + 'static,
        A: Clone + Send + 'static,
    {
        let mut answers = lock(&load.answers);
        if answers.turn != turn {
            return;
        }
        if let Some(kept) = answers
            .kept
            .entry(TypeId::of::<(Q, A)>())
            .or_insert_with(|| Box::new(HashMap::<Q, A>::new()))
            .downcast_mut::<HashMap<Q, A>>()
        {
            kept.insert(question, answer);
        }
    }
    /// The task's load, when it may reuse an answer now. `lasting` also
    /// leaves out a transaction, which could still be rolled back.
    fn usable(lasting: bool) -> Option<(Arc<Load>, u64)> {
        let load = current()?;
        let used = load.reading()?;
        if lasting && used != Use::Shared {
            return None;
        }
        let turn = lock(&load.answers).turn;
        Some((load, turn))
    }

    /// Whether an answer given now would be kept.
    pub fn remembering() -> bool {
        usable(false).is_some()
    }
    /// Whether this is a load whose unit has no transaction open, so that a
    /// row lock would end with its own statement.
    pub fn outside_transaction() -> bool {
        usable(true).is_some()
    }

    /// The answer this load already has, or the one `ask` gives, kept for the
    /// rest of the load. An error is never kept.
    pub async fn remember<Q, A>(question: Q, ask: impl Future<Output = Result<A>>) -> Result<A>
    where
        Q: Eq + Hash + Send + 'static,
        A: Clone + Send + 'static,
    {
        let Some((load, turn)) = usable(false) else {
            return ask.await;
        };
        if let Some(answer) = kept(&load, &question) {
            return Ok(answer);
        }
        let answer = ask.await?;
        // Asking may itself have started to write.
        if load.reading().is_some() {
            keep(&load, turn, question, answer.clone());
        }
        Ok(answer)
    }
    /// The answers to several questions, in their order: the ones this load
    /// already has, and the others from one `ask`, which answers them in the
    /// order given. `None` when no answer may be reused now: the caller then
    /// asks only for what it needs.
    pub async fn remember_each<Q, A, F>(
        questions: Vec<Q>,
        ask: impl FnOnce(Vec<Q>) -> F,
    ) -> Result<Option<Vec<A>>>
    where
        Q: Clone + Eq + Hash + Send + 'static,
        A: Clone + Send + 'static,
        F: Future<Output = Result<Vec<A>>>,
    {
        let Some((load, turn)) = usable(false) else {
            return Ok(None);
        };
        let mut answers: Vec<Option<A>> = questions.iter().map(|q| kept(&load, q)).collect();
        let missing: Vec<Q> = questions
            .iter()
            .zip(&answers)
            .filter(|(_, answer)| answer.is_none())
            .map(|(question, _)| question.clone())
            .collect();
        if !missing.is_empty() {
            let mut asked = Box::pin(ask(missing)).await?.into_iter();
            let keeping = load.reading().is_some();
            for (question, answer) in questions.into_iter().zip(&mut answers) {
                if answer.is_none() {
                    let found = asked.next().ok_or(crate::Error::Internal)?;
                    if keeping {
                        keep(&load, turn, question, found.clone());
                    }
                    *answer = Some(found);
                }
            }
        }
        Ok(answers.into_iter().collect())
    }
    /// Writes the evidence `record` stands for once in a load. One written in
    /// a transaction may be rolled back with it, so it is not counted.
    pub async fn once<Q>(evidence: Q, record: impl Future<Output = Result<()>>) -> Result<()>
    where
        Q: Eq + Hash + Send + 'static,
    {
        // Written earlier in the load and committed: a transaction may lean
        // on it too.
        if let Some((load, _)) = usable(false) {
            if kept::<Q, ()>(&load, &evidence).is_some() {
                return Ok(());
            }
        }
        record.await?;
        if let Some((load, turn)) = usable(true) {
            keep(&load, turn, evidence, ());
        }
        Ok(())
    }
}
