// Copyright (c) 2013-2015 Sandstorm Development Group, Inc. and contributors
// Licensed under the MIT License:
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
// THE SOFTWARE.

use std::pin::Pin;
use std::task::{Context, Poll};

use capnp::Error;
use capnp::any_pointer;
use capnp::capability::Promise;
use capnp::private::capability::{
    ClientHook, ParamsHook, PipelineHook, PipelineOp, RequestHook, ResponseHook, ResultsHook,
};
use capnp::traits::HasStructSize;

use futures::channel::oneshot;
use futures::{Future, FutureExt, TryFutureExt, future};

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::binary_heap::BinaryHeap;
use std::collections::hash_map::{self, HashMap};
use std::mem;
use std::rc::{Rc, Weak};

use crate::attach::Attach;
use crate::local::ResultsDoneHook;
use crate::rpc_capnp::{
    bootstrap, call, cap_descriptor, disembargo, exception, finish, message, message_target,
    payload, promised_answer, resolve, return_,
};
use crate::task_set::TaskSet;
use crate::{broken, local, queued};

pub(crate) type QuestionId = u32;
pub(crate) type AnswerId = QuestionId;
pub(crate) type ExportId = u32;
pub(crate) type ImportId = ExportId;

pub(crate) struct ImportTable<T> {
    slots: HashMap<u32, T>,
}

impl<T> ImportTable<T> {
    pub(crate) fn new() -> Self {
        Self {
            slots: HashMap::new(),
        }
    }
}

struct ExportTable<T> {
    slots: Vec<Option<T>>,

    // prioritize lower values
    free_ids: BinaryHeap<Reverse<u32>>,
}

struct ExportTableIter<'a, T>
where
    T: 'a,
{
    table: &'a ExportTable<T>,
    idx: usize,
}

impl<'a, T> ::std::iter::Iterator for ExportTableIter<'a, T>
where
    T: 'a,
{
    type Item = &'a T;
    fn next(&mut self) -> Option<&'a T> {
        while self.idx < self.table.slots.len() {
            let idx = self.idx;
            self.idx += 1;
            if let Some(v) = &self.table.slots[idx] {
                return Some(v);
            }
        }
        None
    }
}

impl<T> ExportTable<T> {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_ids: BinaryHeap::new(),
        }
    }

    pub(crate) fn erase(&mut self, id: u32) {
        self.slots[id as usize] = None;
        self.free_ids.push(Reverse(id));
    }

    pub(crate) fn push(&mut self, val: T) -> u32 {
        match self.free_ids.pop() {
            Some(Reverse(id)) => {
                self.slots[id as usize] = Some(val);
                id
            }
            None => {
                self.slots.push(Some(val));
                self.slots.len() as u32 - 1
            }
        }
    }

    pub(crate) fn find(&mut self, id: u32) -> Option<&mut T> {
        let idx = id as usize;
        if idx < self.slots.len() {
            self.slots[idx].as_mut()
        } else {
            None
        }
    }

    pub(crate) fn iter(&self) -> ExportTableIter<'_, T> {
        ExportTableIter {
            table: self,
            idx: 0,
        }
    }
}

struct Question<VatId>
where
    VatId: 'static,
{
    is_awaiting_return: bool,

    #[allow(dead_code)]
    param_exports: Vec<ExportId>,

    #[allow(dead_code)]
    is_tail_call: bool,

    /// The local QuestionRef, set to None when it is destroyed.
    self_ref: Option<Weak<RefCell<QuestionRef<VatId>>>>,

    /// If true, don't send a Finish message.
    skip_finish: bool,
}

impl<VatId> Question<VatId> {
    fn new() -> Self {
        Self {
            is_awaiting_return: true,
            param_exports: Vec::new(),
            is_tail_call: false,
            self_ref: None,
            skip_finish: false,
        }
    }
}

/// A reference to an entry on the question table.  Used to detect when the `Finish` message
/// can be sent.
struct QuestionRef<VatId>
where
    VatId: 'static,
{
    connection_state: Rc<ConnectionState<VatId>>,
    id: QuestionId,
    fulfiller: Option<oneshot::Sender<Promise<Response<VatId>, Error>>>,
}

impl<VatId> QuestionRef<VatId> {
    fn new(
        state: Rc<ConnectionState<VatId>>,
        id: QuestionId,
        fulfiller: oneshot::Sender<Promise<Response<VatId>, Error>>,
    ) -> Self {
        Self {
            connection_state: state,
            id,
            fulfiller: Some(fulfiller),
        }
    }
    fn fulfill(&mut self, response: Promise<Response<VatId>, Error>) {
        if let Some(fulfiller) = self.fulfiller.take() {
            let _ = fulfiller.send(response);
        }
    }

    fn reject(&mut self, err: Error) {
        if let Some(fulfiller) = self.fulfiller.take() {
            let _ = fulfiller.send(Promise::err(err));
        }
    }
}

impl<VatId> Drop for QuestionRef<VatId> {
    fn drop(&mut self) {
        let mut questions = self.connection_state.questions.borrow_mut();
        let Some(q) = &mut questions.slots[self.id as usize] else {
            unreachable!()
        };
        if let Ok(ref mut c) = *self.connection_state.connection.borrow_mut() {
            if !q.skip_finish {
                let mut message = c.new_outgoing_message(5);
                {
                    let root: message::Builder = message.get_body().unwrap().init_as();
                    let mut builder = root.init_finish();
                    builder.set_question_id(self.id);

                    // If we're still awaiting a return, then this request is being
                    // canceled, and we're going to ignore any capabilities in the return
                    // message, so set releaseResultCaps true. If we already received the
                    // return, then we've already built local proxies for the caps and will
                    // send Release messages when those are destroyed.
                    builder.set_release_result_caps(q.is_awaiting_return);
                }
                let _ = message.send();
            }
        }

        if q.is_awaiting_return {
            // Still waiting for return, so just remove the QuestionRef pointer from the table.
            q.self_ref = None;
        } else {
            // Call has already returned, so we can now remove it from the table.
            questions.erase(self.id)
        }
    }
}

struct Answer<VatId>
where
    VatId: 'static,
{
    // Send pipelined calls here.  Becomes null as soon as a `Finish` is received.
    pipeline: Option<Box<dyn PipelineHook>>,

    // For locally-redirected calls (Call.sendResultsTo.yourself), this is a promise for the call
    // result, to be picked up by a subsequent `Return`.
    redirected_results: Option<Promise<Response<VatId>, Error>>,

    // The call's context, until the call has sent its `Return`. While this is set, the context
    // is responsible for cleaning up the answer table, and a `Finish` only informs it. Once it
    // is null, a `Finish` removes the entry.
    call_context: Option<Weak<CallContext<VatId>>>,

    call_completion_promise: Option<Promise<(), Error>>,

    // List of exports that were sent in the results.  If the finish has `releaseResultCaps` these
    // will need to be released.
    result_exports: Vec<ExportId>,
}

impl<VatId> Answer<VatId> {
    fn new() -> Self {
        Self {
            pipeline: None,
            redirected_results: None,
            call_context: None,
            call_completion_promise: None,
            result_exports: Vec::new(),
        }
    }
}

// The exact hook named by this wire descriptor. For an unresolved RPC promise
// this is its current import or pipeline, which stays valid after resolution.
struct WrittenDescriptor {
    export: Option<ExportId>,
    target: Box<dyn ClientHook>,
}

pub(crate) struct Export {
    refcount: u32,

    /// If true, this is the canonical export entry for this clientHook, that is,
    /// `exports_by_cap[clientHook]` points to this entry.
    canonical: bool,

    client_hook: Box<dyn ClientHook>,

    // If this export is a promise (not a settled capability), the `resolve_op` represents the
    // ongoing operation to wait for that promise to resolve and then send a `Resolve` message.
    resolve_op: Promise<(), Error>,
}

impl Export {
    fn new(client_hook: Box<dyn ClientHook>) -> Self {
        Self {
            refcount: 1,
            canonical: false,
            client_hook,
            resolve_op: Promise::err(Error::failed("no resolve op".to_string())),
        }
    }
}

pub(crate) struct Import<VatId>
where
    VatId: 'static,
{
    import_client: Weak<RefCell<ImportClient<VatId>>>,

    // Either a copy of importClient, or, in the case of promises, the wrapping PromiseClient.
    // Becomes null when it is discarded *or* when the import is destroyed (e.g. the promise is
    // resolved and the import is no longer needed).
    app_client: Option<WeakClient<VatId>>,

    // If non-null, the import is a promise.
    promise_client_to_resolve: Option<Weak<RefCell<PromiseClient<VatId>>>>,
}

impl<VatId> Import<VatId> {
    fn new(import_client: &Rc<RefCell<ImportClient<VatId>>>) -> Self {
        Self {
            import_client: Rc::downgrade(import_client),
            app_client: None,
            promise_client_to_resolve: None,
        }
    }
}

struct Embargo {
    fulfiller: Option<oneshot::Sender<Result<(), Error>>>,
}

impl Embargo {
    fn new(fulfiller: oneshot::Sender<Result<(), Error>>) -> Self {
        Self {
            fulfiller: Some(fulfiller),
        }
    }
}

fn to_pipeline_ops(
    ops: ::capnp::struct_list::Reader<promised_answer::op::Owned>,
) -> ::capnp::Result<Vec<PipelineOp>> {
    let mut result = Vec::new();
    for op in ops {
        match op.which()? {
            promised_answer::op::Noop(()) => {
                result.push(PipelineOp::Noop);
            }
            promised_answer::op::GetPointerField(idx) => {
                result.push(PipelineOp::GetPointerField(idx));
            }
        }
    }
    Ok(result)
}

fn from_error(error: &Error, mut builder: exception::Builder) {
    let typ = match error.kind {
        ::capnp::ErrorKind::Failed => exception::Type::Failed,
        ::capnp::ErrorKind::Overloaded => exception::Type::Overloaded,
        ::capnp::ErrorKind::Disconnected => exception::Type::Disconnected,
        ::capnp::ErrorKind::Unimplemented => exception::Type::Unimplemented,
        ::capnp::ErrorKind::SettingDynamicCapabilitiesIsUnsupported => {
            exception::Type::Unimplemented
        }
        _ => exception::Type::Failed,
    };
    builder.set_type(typ);
    match error.kind {
        ::capnp::ErrorKind::Failed
        | ::capnp::ErrorKind::Overloaded
        | ::capnp::ErrorKind::Disconnected
        | ::capnp::ErrorKind::Unimplemented => {
            builder.set_reason(error.extra());
        }
        _ => {
            // There is extra information in `error.kind` that is not
            // captured by `typ`. We call `error.to_string()` to allow that
            // information to be recorded in the `reason` field.
            builder.set_reason(error.to_string());
        }
    }

    let details = error.get_details();
    if let Ok(len) = u32::try_from(details.len()) {
        if len > 0 {
            let mut details_builder = builder.init_details(len);
            for (idx, detail) in (0..len).zip(details.iter()) {
                let mut detail_builder = details_builder.reborrow().get(idx);
                detail_builder.set_detail_id(detail.id);
                detail_builder.set_data(&detail.data);
            }
        }
    }
}

fn remote_exception_to_error(exception: exception::Reader) -> Error {
    let (kind, reason) = match (exception.get_type(), exception.get_reason()) {
        (Ok(exception::Type::Failed), Ok(reason)) => (::capnp::ErrorKind::Failed, reason),
        (Ok(exception::Type::Overloaded), Ok(reason)) => (::capnp::ErrorKind::Overloaded, reason),
        (Ok(exception::Type::Disconnected), Ok(reason)) => {
            (::capnp::ErrorKind::Disconnected, reason)
        }
        (Ok(exception::Type::Unimplemented), Ok(reason)) => {
            (::capnp::ErrorKind::Unimplemented, reason)
        }
        _ => return Error::failed("remote exception: (malformed error)".into()),
    };
    let reason_str = reason
        .to_str()
        .unwrap_or("<malformed utf-8 in error reason>");
    let mut err = Error::new(kind, format!("remote exception: {reason_str}"));
    if exception.has_details() {
        let Ok(details_reader) = exception.get_details() else {
            return Error::failed("remote exception: (malformed error)".into());
        };
        for detail in details_reader {
            if detail.has_data() {
                let Ok(data) = detail.get_data() else {
                    return Error::failed("remote exception: (malformed error)".into());
                };
                err.set_detail(detail.get_detail_id(), data.to_vec());
            }
        }
    }
    err
}

pub(crate) struct ConnectionErrorHandler<VatId>
where
    VatId: 'static,
{
    weak_state: Weak<ConnectionState<VatId>>,
}

impl<VatId> ConnectionErrorHandler<VatId> {
    fn new(weak_state: Weak<ConnectionState<VatId>>) -> Self {
        Self { weak_state }
    }
}

impl<VatId> crate::task_set::TaskReaper<capnp::Error> for ConnectionErrorHandler<VatId> {
    fn task_failed(&mut self, error: ::capnp::Error) {
        if let Some(state) = self.weak_state.upgrade() {
            state.disconnect(error)
        }
    }
}

fn drop_disconnect_items<T>(
    items: Vec<T>,
    first_panic: &mut Option<Box<dyn std::any::Any + Send>>,
) {
    // Keep the iterator outside the unwind boundary so a retry starts with the
    // first item whose destructor has not run.
    let mut items = items.into_iter();
    loop {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for item in &mut items {
                drop(item);
            }
        })) {
            Ok(()) => return,
            Err(panic) if first_panic.is_none() => *first_panic = Some(panic),
            Err(panic) => {
                if let Err(panic) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(panic)))
                {
                    // Dropping the nested payload could panic again.
                    mem::forget(panic);
                }
            }
        }
    }
}

pub struct ConnectionState<VatId>
where
    VatId: 'static,
{
    bootstrap_cap: Box<dyn ClientHook>,
    exports: RefCell<ExportTable<Export>>,
    questions: RefCell<ExportTable<Question<VatId>>>,
    answers: RefCell<ImportTable<Answer<VatId>>>,
    imports: RefCell<ImportTable<Import<VatId>>>,

    /// Exports keyed by ClientHook::get_ptr().
    exports_by_cap: RefCell<HashMap<usize, ExportId>>,

    embargoes: RefCell<ExportTable<Embargo>>,

    tasks: RefCell<Option<crate::task_set::TaskSetHandle<capnp::Error>>>,
    connection: RefCell<::std::result::Result<Box<dyn crate::Connection<VatId>>, ::capnp::Error>>,
    disconnect_fulfiller: RefCell<Option<oneshot::Sender<Promise<(), Error>>>>,

    // Set when `disconnect()` is called. Resolves once the connection's `shutdown()`
    // has completed. `Disconnector` futures wait on a clone of this.
    disconnect_promise: RefCell<Option<future::Shared<Promise<(), Error>>>>,

    client_downcast_map: RefCell<HashMap<usize, WeakClient<VatId>>>,
}

impl<VatId> ConnectionState<VatId> {
    pub fn new(
        bootstrap_cap: Box<dyn ClientHook>,
        connection: Box<dyn crate::Connection<VatId>>,
        disconnect_fulfiller: oneshot::Sender<Promise<(), Error>>,
    ) -> (TaskSet<Error>, Rc<Self>) {
        let state = Rc::new(Self {
            bootstrap_cap,
            exports: RefCell::new(ExportTable::new()),
            questions: RefCell::new(ExportTable::new()),
            answers: RefCell::new(ImportTable::new()),
            imports: RefCell::new(ImportTable::new()),
            exports_by_cap: RefCell::new(HashMap::new()),
            embargoes: RefCell::new(ExportTable::new()),
            tasks: RefCell::new(None),
            connection: RefCell::new(Ok(connection)),
            disconnect_fulfiller: RefCell::new(Some(disconnect_fulfiller)),
            disconnect_promise: RefCell::new(None),
            client_downcast_map: RefCell::new(HashMap::new()),
        });
        let (mut handle, tasks) =
            TaskSet::new(Box::new(ConnectionErrorHandler::new(Rc::downgrade(&state))));

        handle.add(Self::message_loop(Rc::downgrade(&state)));
        *state.tasks.borrow_mut() = Some(handle);
        (tasks, state)
    }

    fn new_outgoing_message(
        &self,
        first_segment_words: u32,
    ) -> capnp::Result<Box<dyn crate::OutgoingMessage>> {
        match self.connection.borrow_mut().as_mut() {
            Err(e) => Err(e.clone()),
            Ok(c) => Ok(c.new_outgoing_message(first_segment_words)),
        }
    }

    fn disconnect(&self, error: ::capnp::Error) {
        // Set our connection state to Err now so that no one tries to write any messages to it in
        // their destructors, and so that any reentrant call to disconnect() returns early.
        let mut connection = {
            let mut slot = self.connection.borrow_mut();
            if slot.is_err() {
                // Already disconnected.
                return;
            }
            let Ok(c) = mem::replace(&mut *slot, Err(error.clone())) else {
                unreachable!()
            };
            c
        };

        // Carefully pull all the objects out of the tables prior to releasing them because their
        // destructors could come back and mess with the tables.
        let mut pipelines_to_release = Vec::new();
        let mut clients_to_release = Vec::new();
        let mut redirects_to_release = Vec::new();
        let mut resolve_ops_to_release = Vec::new();

        for q in self.questions.borrow().iter() {
            if let Some(ref weak_question_ref) = q.self_ref {
                if let Some(question_ref) = weak_question_ref.upgrade() {
                    question_ref.borrow_mut().reject(error.clone());
                }
            }
        }

        {
            let answer_slots = &mut self.answers.borrow_mut().slots;
            for ref mut answer in answer_slots.values_mut() {
                redirects_to_release.push(answer.redirected_results.take());
                pipelines_to_release.push(answer.pipeline.take());
            }
        }

        let len = self.exports.borrow().slots.len();
        for idx in 0..len {
            if let Some(exp) = self.exports.borrow_mut().slots[idx].take() {
                let Export {
                    client_hook,
                    resolve_op,
                    ..
                } = exp;
                clients_to_release.push(client_hook);
                resolve_ops_to_release.push(resolve_op);
            }
        }
        *self.exports.borrow_mut() = ExportTable::new();
        self.exports_by_cap.borrow_mut().clear();

        {
            let import_slots = &mut self.imports.borrow_mut().slots;
            for ref mut import in import_slots.values_mut() {
                if let Some(f) = import.promise_client_to_resolve.take() {
                    if let Some(promise_client) = f.upgrade() {
                        promise_client.borrow_mut().resolve(Err(error.clone()));
                    }
                }
            }
        }

        let len = self.embargoes.borrow().slots.len();
        for idx in 0..len {
            if let Some(ref mut emb) = self.embargoes.borrow_mut().slots[idx] {
                if let Some(f) = emb.fulfiller.take() {
                    let _ = f.send(Err(error.clone()));
                }
            }
        }
        *self.embargoes.borrow_mut() = ExportTable::new();

        let mut first_panic = None;
        drop_disconnect_items(pipelines_to_release, &mut first_panic);
        drop_disconnect_items(clients_to_release, &mut first_panic);
        drop_disconnect_items(resolve_ops_to_release, &mut first_panic);
        drop_disconnect_items(redirects_to_release, &mut first_panic);

        let mut message = connection.new_outgoing_message(100); // TODO estimate size
        {
            let builder = message
                .get_body()
                .unwrap()
                .init_as::<message::Builder>()
                .init_abort();
            from_error(&error, builder);
        }
        let _ = message.send();

        let promise = connection.shutdown(Err(error)).then(|r| match r {
            Ok(()) => Promise::ok(()),
            Err(e) => {
                if e.kind != ::capnp::ErrorKind::Disconnected {
                    // Don't report disconnects as an error.
                    Promise::err(e)
                } else {
                    Promise::ok(())
                }
            }
        });
        let shutdown_promise = Promise::from_future(promise.attach(connection)).shared();
        *self.disconnect_promise.borrow_mut() = Some(shutdown_promise.clone());
        let Some(fulfiller) = self.disconnect_fulfiller.borrow_mut().take() else {
            unreachable!()
        };
        let _ = fulfiller.send(Promise::from_future(shutdown_promise));
        if let Some(panic) = first_panic {
            std::panic::resume_unwind(panic);
        }
    }

    // Transform a future into a promise that gets executed even if it is never polled.
    // Dropping the returned promise cancels the computation.
    fn eagerly_evaluate<T, F>(&self, task: F) -> Promise<T, Error>
    where
        F: Future<Output = Result<T, Error>> + 'static + Unpin,
        T: 'static,
    {
        let (tx, rx) = oneshot::channel::<Result<T, Error>>();
        let (tx2, rx2) = oneshot::channel::<()>();
        let f1 = Box::pin(task.map(move |r| {
            let _ = tx.send(r);
        })) as Pin<Box<dyn Future<Output = ()> + Unpin>>;
        let f2 = Box::pin(rx2.map(drop)) as Pin<Box<dyn Future<Output = ()> + Unpin>>;

        // Cancellation must win when both futures are ready. An export may have
        // been released and its ID reused before this task is polled again;
        // running its resolution then would send Resolve for the new export.
        self.add_task(future::select(f2, f1).map(|_| Ok(())));
        Promise::from_future(rx.map_err(crate::canceled_to_error).map(|r| {
            drop(tx2);
            r?
        }))
    }

    fn add_task<F>(&self, task: F)
    where
        F: Future<Output = Result<(), Error>> + 'static,
    {
        if let Some(ref mut tasks) = *self.tasks.borrow_mut() {
            tasks.add(task);
        }
    }

    pub fn bootstrap(state: &Rc<Self>) -> Box<dyn ClientHook> {
        if let Err(e) = &*state.connection.borrow() {
            return broken::new_cap(e.clone());
        }
        let question_id = state.questions.borrow_mut().push(Question::new());

        let (fulfiller, promise) = oneshot::channel();
        let promise = promise.map_err(crate::canceled_to_error);
        let promise = promise.and_then(|response_promise| response_promise);
        let question_ref = Rc::new(RefCell::new(QuestionRef::new(
            state.clone(),
            question_id,
            fulfiller,
        )));
        let promise = promise.attach(question_ref.clone());
        match state.questions.borrow_mut().slots[question_id as usize] {
            Some(ref mut q) => {
                q.self_ref = Some(Rc::downgrade(&question_ref));
            }
            None => unreachable!(),
        }
        match *state.connection.borrow_mut() {
            Ok(ref mut c) => {
                let mut message = c.new_outgoing_message(5);
                {
                    let mut builder = message
                        .get_body()
                        .unwrap()
                        .init_as::<message::Builder>()
                        .init_bootstrap();
                    builder.set_question_id(question_id);
                }
                let _ = message.send();
            }
            Err(_) => panic!(),
        }

        let pipeline = Pipeline::new(state, question_ref, Some(Promise::from_future(promise)));
        pipeline.get_pipelined_cap_move(Vec::new())
    }

    fn message_loop(weak_state: Weak<Self>) -> Promise<(), capnp::Error> {
        let Some(state) = weak_state.upgrade() else {
            return Promise::err(Error::disconnected(
                "message loop cannot continue without a connection".into(),
            ));
        };

        let promise = match *state.connection.borrow_mut() {
            Err(_) => return Promise::ok(()),
            Ok(ref mut connection) => connection.receive_incoming_message(),
        };

        // The connection state can be dropped while the receive is pending: disconnect() clears
        // the RpcSystem's reference, but this task keeps running in the RpcSystem's task set.
        // The connection is then already torn down, so the loop just ends.
        Promise::from_future(async move {
            match promise.await? {
                Some(m) => {
                    Self::handle_message(&weak_state, m)?;
                    if let Some(state) = weak_state.upgrade() {
                        state.add_task(Self::message_loop(weak_state));
                    }
                }
                None => {
                    if let Some(state) = weak_state.upgrade() {
                        state.disconnect(Error::disconnected("Peer disconnected.".to_string()));
                    }
                }
            }
            Ok(())
        })
    }

    fn send_unimplemented(
        connection_state: &Rc<Self>,
        message: &dyn crate::IncomingMessage,
    ) -> capnp::Result<()> {
        let mut out_message = connection_state.new_outgoing_message(50)?; // XXX size hint
        {
            let mut root: message::Builder = out_message.get_body()?.get_as()?;
            root.set_unimplemented(message.get_body()?.get_as()?)?;
        }
        let _ = out_message.send();
        Ok(())
    }

    fn handle_unimplemented(
        connection_state: &Rc<Self>,
        message: message::Reader,
    ) -> capnp::Result<()> {
        match message.which()? {
            message::Resolve(resolve) => {
                let resolve = resolve?;
                match resolve.which()? {
                    resolve::Cap(c) => match c?.which()? {
                        cap_descriptor::None(()) => (),
                        cap_descriptor::SenderHosted(export_id) => {
                            connection_state.release_export(export_id, 1)?;
                        }
                        cap_descriptor::SenderPromise(export_id) => {
                            connection_state.release_export(export_id, 1)?;
                        }
                        cap_descriptor::ReceiverAnswer(_) | cap_descriptor::ReceiverHosted(_) => (),
                        cap_descriptor::ThirdPartyHosted(_) => {
                            return Err(Error::failed(
                                "Peer claims we resolved a ThirdPartyHosted cap.".to_string(),
                            ));
                        }
                    },
                    resolve::Exception(_) => (),
                }
            }
            _ => {
                return Err(Error::failed(
                    "Peer did not implement required RPC message type.".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn handle_bootstrap(
        connection_state: &Rc<Self>,
        bootstrap: bootstrap::Reader,
    ) -> capnp::Result<()> {
        use ::capnp::traits::ImbueMut;

        let answer_id = bootstrap.get_question_id();
        if connection_state.connection.borrow().is_err() {
            // Disconnected; ignore.
            return Ok(());
        }

        let mut response = connection_state.new_outgoing_message(10)?;

        let mut bootstrap_cap = None;
        let result_exports = {
            let mut ret = response
                .get_body()?
                .init_as::<message::Builder>()
                .init_return();
            ret.set_answer_id(answer_id);

            let cap = connection_state.bootstrap_cap.clone();
            let mut cap_table = Vec::new();
            let mut payload = ret.init_results();
            {
                let mut content = payload.reborrow().get_content();
                content.imbue_mut(&mut cap_table);
                content.set_as_capability(cap);
            }
            assert_eq!(cap_table.len(), 1);

            Self::write_descriptors(connection_state, &cap_table, payload, |target| {
                bootstrap_cap = target
            })?
        };

        let slots = &mut connection_state.answers.borrow_mut().slots;
        let hash_map::Entry::Vacant(slot) = slots.entry(answer_id) else {
            connection_state.release_exports(&result_exports)?;
            return Err(Error::failed("questionId is already in use".to_string()));
        };
        let mut answer = Answer::new();
        answer.result_exports = result_exports;
        answer.pipeline = Some(Box::new(SingleCapPipeline::new(bootstrap_cap.unwrap())));
        slot.insert(answer);

        let _ = response.send();
        Ok(())
    }

    // Transfer ownership of the computation, so that a subsequent Finish for the
    // forwarded call cannot cancel work still needed by the original caller.
    fn take_redirected_results(
        &self,
        id: AnswerId,
    ) -> capnp::Result<Promise<Response<VatId>, Error>> {
        let (results, context) = {
            let mut answers = self.answers.borrow_mut();
            let answer = answers.slots.get_mut(&id).ok_or_else(|| {
                Error::failed(format!("Invalid answer ID {id} in takeFromOtherQuestion"))
            })?;
            let results = answer.redirected_results.take().ok_or_else(|| {
                Error::failed(format!(
                    "Answer {id} has no unclaimed sendResultsTo.yourself result"
                ))
            })?;
            (
                results,
                answer.call_context.as_ref().and_then(Weak::upgrade),
            )
        };
        // Acknowledge the transfer even if the call is still running. If the call has already
        // completed, its context sent this `Return` when it was dropped.
        if let Some(context) = context {
            context.send_redirect_return();
        }
        Ok(results)
    }

    fn discard_redirected_results(&self, id: AnswerId) -> capnp::Result<()> {
        if self
            .answers
            .borrow()
            .slots
            .get(&id)
            .is_some_and(|a| a.redirected_results.is_some())
        {
            drop(self.take_redirected_results(id)?);
        }
        Ok(())
    }

    fn handle_finish(connection_state: &Rc<Self>, finish: finish::Reader) -> capnp::Result<()> {
        let answer_id = finish.get_question_id();
        let mut exports_to_release = Vec::new();

        // Delay release of these things until the answer table is no longer borrowed, because
        // their destructors can modify the table.
        let mut answer_to_release = None;
        let mut context_to_release = None;
        let pipeline_to_release;
        let redirect_to_release;
        let promise_to_release;

        {
            let answers_slots = &mut connection_state.answers.borrow_mut().slots;
            let hash_map::Entry::Occupied(mut entry) = answers_slots.entry(answer_id) else {
                // The `Finish` message targets a question ID that isn't present in our answer table.
                // Probably, we sent a `Return` with `noFinishNeeded = true`, but the other side didn't
                // recognize this hint and sent a `Finish` anyway, or the `Finish` was already in-flight at
                // the time we sent the `Return`. We can silently ignore this.
                return Ok(());
            };
            let answer = entry.get_mut();

            if finish.get_release_result_caps() {
                exports_to_release = ::std::mem::take(&mut answer.result_exports);
            }

            // If the pipeline has not been cloned, releasing these cancels the call.
            pipeline_to_release = answer.pipeline.take();
            redirect_to_release = answer.redirected_results.take();
            promise_to_release = answer.call_completion_promise.take();

            match answer.call_context.as_ref().and_then(Weak::upgrade) {
                Some(context) => {
                    // The call has not sent its `Return` yet. Inform the call context that it
                    // is now its job to clean up the answer table.
                    context.finish();
                    context_to_release = Some(context);
                }
                None => {
                    // The call context is already gone so we can tear down the Answer here.
                    answer_to_release = Some(entry.remove());
                }
            }
        }

        drop(pipeline_to_release);
        drop(redirect_to_release);
        drop(promise_to_release);
        drop(context_to_release);
        drop(answer_to_release);

        connection_state.release_exports(&exports_to_release)?;
        Ok(())
    }

    fn handle_resolve(connection_state: &Rc<Self>, resolve: resolve::Reader) -> capnp::Result<()> {
        let replacement_or_error = match resolve.which()? {
            resolve::Cap(c) => match Self::receive_cap(connection_state, c?)? {
                Some(cap) => Ok(cap),
                None => {
                    return Err(Error::failed(
                        "'Resolve' contained 'CapDescriptor.none'.".to_string(),
                    ));
                }
            },
            resolve::Exception(e) => {
                // We can't set `replacement` to a new broken cap here because this will
                // confuse PromiseClient::Resolve() into thinking that the remote
                // promise resolved to a local capability and therefore a Disembargo is
                // needed. We must actually reject the promise.
                Err(remote_exception_to_error(e?))
            }
        };

        // If the import is in the table, fulfill it.
        let slots = &mut connection_state.imports.borrow_mut().slots;
        if let Some(import) = slots.get_mut(&resolve.get_promise_id()) {
            match import.promise_client_to_resolve.take() {
                Some(weak_promise_client) => {
                    if let Some(promise_client) = weak_promise_client.upgrade() {
                        promise_client.borrow_mut().resolve(replacement_or_error);
                    }
                }
                None => {
                    return Err(Error::failed(
                        "Got 'Resolve' for a non-promise import.".to_string(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn handle_disembargo(
        connection_state: &Rc<Self>,
        disembargo: disembargo::Reader,
    ) -> capnp::Result<()> {
        let context = disembargo.get_context();
        match context.which()? {
            disembargo::context::SenderLoopback(embargo_id) => {
                let mut target = connection_state.get_message_target(disembargo.get_target()?)?;
                let connection_state_ref = connection_state.clone();
                connection_state.add_task(async move {
                    // The target can be a promise that is still forwarding earlier calls, such
                    // as a `set_pipeline()` capability after `Return`. Those calls go first.
                    target.when_resolved().await?;
                    while let Some(resolved) = target.get_resolved() {
                        target = resolved;
                    }
                    if target.get_brand() != connection_state_ref.get_brand() {
                        return Err(Error::failed(
                            "'Disembargo' of type 'senderLoopback' sent to an object that does not \
                             point back to the sender."
                                .to_string(),
                        ));
                    }
                    if let Ok(ref mut c) = *connection_state_ref.connection.borrow_mut() {
                        let mut message = c.new_outgoing_message(100); // TODO estimate size
                        {
                            let root: message::Builder = message.get_body()?.init_as();
                            let mut disembargo = root.init_disembargo();
                            disembargo
                                .reborrow()
                                .init_context()
                                .set_receiver_loopback(embargo_id);

                            let redirect =
                                match Client::from_ptr(target.get_ptr(), &connection_state_ref) {
                                    Some(c) => c.write_target(disembargo.init_target()),
                                    None => unreachable!(),
                                };
                            if redirect.is_some() {
                                return Err(Error::failed(
                                    "'Disembargo' of type 'senderLoopback' sent to an object that \
                                     does not appear to have been the subject of a previous \
                                     'Resolve' message."
                                        .to_string(),
                                ));
                            }
                        }
                        let _ = message.send();
                    }
                    Ok(())
                });
            }
            disembargo::context::ReceiverLoopback(embargo_id) => {
                if let Some(embargo) = connection_state.embargoes.borrow_mut().find(embargo_id) {
                    let fulfiller = embargo.fulfiller.take().unwrap();
                    let _ = fulfiller.send(Ok(()));
                } else {
                    return Err(Error::failed(
                        "Invalid embargo ID in `Disembargo.context.receiverLoopback".to_string(),
                    ));
                }
                connection_state.embargoes.borrow_mut().erase(embargo_id);
            }
            disembargo::context::Accept(_) => {
                return Err(Error::unimplemented(
                    "Disembargo::Context::Accept not implemented".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn handle_message(
        weak_state: &Weak<Self>,
        message: Box<dyn crate::IncomingMessage>,
    ) -> ::capnp::Result<()> {
        let Some(connection_state) = weak_state.upgrade() else {
            return Err(Error::disconnected(
                "handle_message() cannot continue without a connection".into(),
            ));
        };

        let reader = message.get_body()?.get_as::<message::Reader>()?;
        match reader.which() {
            Ok(message::Unimplemented(message)) => {
                Self::handle_unimplemented(&connection_state, message?)?
            }
            Ok(message::Abort(abort)) => return Err(remote_exception_to_error(abort?)),
            Ok(message::Bootstrap(bootstrap)) => {
                Self::handle_bootstrap(&connection_state, bootstrap?)?
            }
            Ok(message::Call(call)) => {
                let call = call?;
                let capability = connection_state.get_message_target(call.get_target()?)?;
                let (interface_id, method_id, question_id, cap_table_array, redirect_results) = {
                    let redirect_results = match call.get_send_results_to().which()? {
                        call::send_results_to::Caller(()) => false,
                        call::send_results_to::Yourself(()) => true,
                        call::send_results_to::ThirdParty(_) => {
                            return Err(Error::failed(
                                "Unsupported `Call.sendResultsTo`.".to_string(),
                            ));
                        }
                    };
                    let payload = call.get_params()?;

                    (
                        call.get_interface_id(),
                        call.get_method_id(),
                        call.get_question_id(),
                        Self::receive_caps(&connection_state, payload.get_cap_table()?)?,
                        redirect_results,
                    )
                };

                if connection_state
                    .answers
                    .borrow()
                    .slots
                    .contains_key(&question_id)
                {
                    return Err(Error::failed(format!(
                        "Received a new call on in-use question id {question_id}"
                    )));
                }

                let params = Params::new(message, cap_table_array);

                let context = CallContext::new(&connection_state, question_id, redirect_results);
                let mut answer = Answer::new();
                answer.call_context = Some(Rc::downgrade(&context));

                // We checked above that the ID is not in use. Insert the answer before anything
                // can drop `context`, which will look for its entry in the table.
                connection_state
                    .answers
                    .borrow_mut()
                    .slots
                    .insert(question_id, answer);

                let (results_inner_fulfiller, results_inner_promise) = oneshot::channel();
                let results_inner_promise = results_inner_promise.map_err(crate::canceled_to_error);

                let (pipeline_sender, mut pipeline) = queued::Pipeline::new();
                let results = Results::new(
                    context,
                    results_inner_fulfiller,
                    Some(pipeline_sender.weak_clone()),
                );

                let call_promise =
                    capability.call(interface_id, method_id, Box::new(params), Box::new(results));

                let completion = call_promise
                    .then(move |call_result| {
                        results_inner_promise.map(move |result| {
                            ResultsDone::from_results_inner(result, call_result, pipeline_sender)
                        })
                    })
                    .shared();
                pipeline.drive(completion.clone().map(|_| Ok(())));

                let mut answers = connection_state.answers.borrow_mut();
                let answer = answers.slots.get_mut(&question_id).unwrap();
                answer.pipeline = Some(Box::new(pipeline));
                if redirect_results {
                    answer.redirected_results = Some(
                        connection_state.eagerly_evaluate(completion.map_ok(Response::redirected)),
                    );
                } else {
                    answer.call_completion_promise =
                        Some(connection_state.eagerly_evaluate(completion.map(|_| Ok(()))));
                }
            }
            Ok(message::Return(oret)) => {
                let ret = oret?;
                let question_id = ret.get_answer_id();

                let mut questions = connection_state.questions.borrow_mut();
                match questions.find(question_id) {
                    Some(ref mut question) => {
                        question.is_awaiting_return = false;
                        if ret.get_no_finish_needed() {
                            question.skip_finish = true;
                        }
                        match question.self_ref {
                            Some(ref question_ref) => match ret.which()? {
                                return_::Results(results) => {
                                    let cap_table = Self::receive_caps(
                                        &connection_state,
                                        results?.get_cap_table()?,
                                    )?;

                                    let question_ref =
                                        question_ref.upgrade().expect("dangling question ref?");
                                    let response = Response::new(
                                        connection_state.clone(),
                                        question_ref.clone(),
                                        message,
                                        cap_table,
                                    );
                                    question_ref.borrow_mut().fulfill(Promise::ok(response));
                                }
                                return_::Exception(e) => {
                                    let tmp =
                                        question_ref.upgrade().expect("dangling question ref?");
                                    tmp.borrow_mut().reject(remote_exception_to_error(e?));
                                }
                                return_::Canceled(_) => {
                                    Self::send_unimplemented(&connection_state, message.as_ref())?;
                                }
                                return_::ResultsSentElsewhere(_) => {
                                    Self::send_unimplemented(&connection_state, message.as_ref())?;
                                }
                                return_::TakeFromOtherQuestion(id) => {
                                    let recipient =
                                        question_ref.upgrade().expect("dangling question ref?");
                                    drop(questions);
                                    let result = connection_state.take_redirected_results(id)?;
                                    recipient.borrow_mut().fulfill(result);
                                }
                                return_::AwaitFromThirdParty(_) => {
                                    drop(questions);
                                    Self::send_unimplemented(&connection_state, message.as_ref())?;
                                }
                            },
                            None => {
                                // Looks like this question was canceled earlier, so `Finish`
                                // was already sent, with `releaseResultCaps` set true so that
                                // we don't have to release them here. We can go ahead and
                                // delete it from the table.
                                questions.erase(question_id);
                                drop(questions);
                                if let return_::TakeFromOtherQuestion(id) = ret.which()? {
                                    connection_state.discard_redirected_results(id)?;
                                }
                            }
                        }
                    }
                    None => {
                        return Err(Error::failed(format!(
                            "Invalid question ID in Return message: {question_id}"
                        )));
                    }
                }
            }
            Ok(message::Finish(finish)) => Self::handle_finish(&connection_state, finish?)?,
            Ok(message::Resolve(resolve)) => Self::handle_resolve(&connection_state, resolve?)?,
            Ok(message::Release(release)) => {
                let release = release?;
                connection_state.release_export(release.get_id(), release.get_reference_count())?;
            }
            Ok(message::Disembargo(disembargo)) => {
                Self::handle_disembargo(&connection_state, disembargo?)?
            }
            Ok(
                message::Provide(_)
                | message::Accept(_)
                | message::ThirdPartyAnswer(_)
                | message::Join(_)
                | message::ObsoleteSave(_)
                | message::ObsoleteDelete(_),
            )
            | Err(::capnp::NotInSchema(_)) => {
                Self::send_unimplemented(&connection_state, message.as_ref())?;
            }
        }
        Ok(())
    }

    fn release_export(&self, id: ExportId, refcount: u32) -> ::capnp::Result<()> {
        let mut exports = self.exports.borrow_mut();
        let Some(e) = exports.find(id) else {
            return Err(Error::failed(
                "Tried to release invalid export ID.".to_string(),
            ));
        };
        if refcount > e.refcount {
            return Err(Error::failed(
                "Tried to drop export's refcount below zero.".to_string(),
            ));
        }
        e.refcount -= refcount;
        if e.refcount == 0 {
            let client_ptr = e.client_hook.get_ptr();
            if e.canonical {
                self.exports_by_cap.borrow_mut().remove(&client_ptr);
            }
            exports.erase(id);
        }
        Ok(())
    }

    fn release_exports(&self, exports: &[ExportId]) -> ::capnp::Result<()> {
        for &export_id in exports {
            self.release_export(export_id, 1)?;
        }
        Ok(())
    }

    fn get_brand(&self) -> usize {
        self as *const _ as usize
    }

    fn get_message_target(
        &self,
        target: message_target::Reader,
    ) -> ::capnp::Result<Box<dyn ClientHook>> {
        match target.which()? {
            message_target::ImportedCap(export_id) => {
                match self.exports.borrow().slots.get(export_id as usize) {
                    Some(Some(exp)) => Ok(exp.client_hook.clone()),
                    _ => Err(Error::failed(
                        "Message target is not a current export ID.".to_string(),
                    )),
                }
            }
            message_target::PromisedAnswer(promised_answer) => {
                let promised_answer = promised_answer?;
                let question_id = promised_answer.get_question_id();

                let pipeline = match self.answers.borrow().slots.get(&question_id) {
                    None => Box::new(broken::Pipeline::new(Error::failed(
                        "Pipeline call on a request that returned no capabilities or was already closed.".to_string(),
                    ))) as Box<dyn PipelineHook>,
                    Some(base) => {
                        match base.pipeline {
                            Some(ref pipeline) => pipeline.add_ref(),
                            None => Box::new(broken::Pipeline::new(Error::failed(
                                "Pipeline call on a request that returned not capabilities or was \
                                 already closed."
                                    .to_string(),
                            ))) as Box<dyn PipelineHook>,
                        }
                    }
                };
                let ops = to_pipeline_ops(promised_answer.get_transform()?)?;
                Ok(pipeline.get_pipelined_cap(&ops))
            }
        }
    }

    /// If calls to the given capability should pass over this connection, fill in `target`
    /// appropriately for such a call and return None. Otherwise, return a `ClientHook` to which
    /// the call should be forwarded; the caller should then delegate the call to that `ClientHook`.
    ///
    /// The main case where this ends up returning Some(_) is if `cap` is a promise that has
    /// recently resolved. The application might have started building a request before the promise
    /// resolved, and so the request may have been built on the assumption that it would be sent over
    /// this network connection, but then the promise resolved to point somewhere else before the
    /// request was sent. Now the request has to be redirected to the new target instead.
    fn write_target(
        &self,
        cap: &dyn ClientHook,
        target: message_target::Builder,
    ) -> Option<Box<dyn ClientHook>> {
        if cap.get_brand() == self.get_brand() {
            match Client::from_ptr(cap.get_ptr(), self) {
                Some(c) => c.write_target(target),
                None => unreachable!(),
            }
        } else {
            Some(cap.add_ref())
        }
    }

    /// Implements exporting of a promise.  The promise has been exported under the given ID, and is
    /// to eventually resolve to the ClientHook produced by `promise`.  This method waits for that
    /// resolve to happen and then sends the appropriate `Resolve` message to the peer.
    #[allow(clippy::await_holding_refcell_ref)] // https://github.com/rust-lang/rust-clippy/issues/6353
    fn resolve_exported_promise(
        state: &Rc<Self>,
        export_id: ExportId,
        promise: Promise<Box<dyn ClientHook>, Error>,
    ) -> Promise<(), Error> {
        let weak_connection_state = Rc::downgrade(state);
        state.eagerly_evaluate(Promise::from_future(async move {
            let resolution_result = promise.await;
            let connection_state = weak_connection_state
                .upgrade()
                .expect("dangling connection state?");

            match resolution_result {
                Ok(resolution) => {
                    let mut resolution = resolution;
                    while let Some(inner) = resolution.get_resolved() {
                        resolution = inner;
                    }

                    let brand = resolution.get_brand();

                    // Update the export table to point at this object instead. We know that our
                    // entry in the export table is still live because when it is destroyed the
                    // asynchronous resolution task (i.e. this code) is canceled.
                    let mut exports = connection_state.exports.borrow_mut();
                    let Some(exp) = exports.find(export_id) else {
                        return Err(Error::failed("export table entry not found".to_string()));
                    };

                    if exp.canonical {
                        connection_state
                            .exports_by_cap
                            .borrow_mut()
                            .remove(&exp.client_hook.get_ptr());
                    }
                    exp.client_hook = resolution.clone();

                    // The export now points to `resolution`, but it is not necessarily the
                    // canonical export for `resolution`. The export itself still represents
                    // the promise that ended up resolving to `resolution`, but `resolution`
                    // itself also needs to be exported under a separate export ID to
                    // distinguish from the promise. (Unless it's also a promise, see the next
                    // bit...)
                    exp.canonical = false;

                    if brand != connection_state.get_brand() {
                        // We're resolving to a local capability. If we're resolving to a promise,
                        // we might be able to reuse our export table entry and avoid sending a
                        // message.
                        if let Some(promise) = resolution.when_more_resolved() {
                            // We're replacing a promise with another local promise. In this case,
                            // we might actually be able to just reuse the existing export table
                            // entry to represent the new promise -- unless it already has an entry.
                            // Let's check.

                            let mut exports_by_cap = connection_state.exports_by_cap.borrow_mut();

                            let replacement_export_id =
                                match exports_by_cap.entry(exp.client_hook.get_ptr()) {
                                    hash_map::Entry::Occupied(occ) => *occ.get(),
                                    hash_map::Entry::Vacant(vac) => {
                                        // The replacement capability isn't previously exported,
                                        // so assign it to the existing table entry.
                                        vac.insert(export_id);
                                        export_id
                                    }
                                };
                            if replacement_export_id == export_id {
                                // The new promise was not already in the table, therefore the existing
                                // export table entry has now been repurposed to represent it. There is
                                // no need to send a resolve message at all. We do, however, have to
                                // start resolving the next promise.
                                exp.canonical = true;
                                drop(exports);
                                drop(exports_by_cap);
                                return Self::resolve_exported_promise(
                                    &connection_state,
                                    export_id,
                                    promise,
                                )
                                .await;
                            }
                        }
                    }
                    // Prevent a double borrow in write_descriptor() below.
                    drop(exports);

                    // OK, we have to send a `Resolve` message.
                    let mut message = connection_state.new_outgoing_message(15)?;
                    {
                        let root: message::Builder = message.get_body()?.get_as()?;
                        let mut resolve = root.init_resolve();
                        resolve.set_promise_id(export_id);
                        let described = Self::write_descriptor(
                            &connection_state,
                            resolution,
                            resolve.init_cap(),
                        )?;
                        // Calls addressed to this export must keep following the route we advertised.
                        let old = {
                            let mut exports = connection_state.exports.borrow_mut();
                            let exp = exports.find(export_id).ok_or_else(|| {
                                Error::failed("export disappeared during Resolve".into())
                            })?;
                            mem::replace(&mut exp.client_hook, described.target)
                        };
                        drop(old);
                    }
                    let _ = message.send();
                    Ok(())
                }
                Err(e) => {
                    // send error resolution
                    let mut message = connection_state.new_outgoing_message(15)?;
                    {
                        let root: message::Builder = message.get_body()?.get_as()?;
                        let mut resolve = root.init_resolve();
                        resolve.set_promise_id(export_id);
                        from_error(&e, resolve.init_exception());
                    }
                    let _ = message.send();
                    Ok(())
                }
            }
        }))
    }

    fn write_descriptor(
        state: &Rc<Self>,
        mut inner: Box<dyn ClientHook>,
        mut descriptor: cap_descriptor::Builder,
    ) -> ::capnp::Result<WrittenDescriptor> {
        // Find the innermost wrapped capability.
        while let Some(resolved) = inner.get_resolved() {
            inner = resolved;
        }
        if inner.get_brand() == state.get_brand() {
            if let Some(c) = Client::from_ptr(inner.get_ptr(), state) {
                return c.write_descriptor(descriptor);
            }
            // The hook claims to belong to this connection but the downcast
            // map has no live entry for it (e.g. a stale entry left by a
            // since-dropped duplicate wrapper — see the reuse logic in
            // `import()`). The hook itself still works for calls, so fall
            // through and export it as if it were foreign: the receiver gets
            // a functioning capability (at the cost of an extra round-trip)
            // instead of the event loop panicking.
        }
        {
            let ptr = inner.get_ptr();
            // The capability hooks above may have disconnected us.
            if let Err(e) = &*state.connection.borrow() {
                return Err(e.clone());
            }
            let contains_key = state.exports_by_cap.borrow().contains_key(&ptr);
            if contains_key {
                // We've already seen and exported this capability before.  Just up the refcount.
                let export_id = state.exports_by_cap.borrow()[&ptr];
                descriptor.set_sender_hosted(export_id);
                // Should never fail because exports_by_cap should match exports.
                state.exports.borrow_mut().find(export_id).unwrap().refcount += 1;
                Ok(WrittenDescriptor {
                    export: Some(export_id),
                    target: inner,
                })
            } else {
                // This is the first time we've seen this capability.

                let mut exp = Export::new(inner.clone());
                // add_ref() can also call back into the connection.
                if let Err(e) = &*state.connection.borrow() {
                    return Err(e.clone());
                }
                exp.canonical = true;
                let export_id = state.exports.borrow_mut().push(exp);
                state.exports_by_cap.borrow_mut().insert(ptr, export_id);
                match inner.when_more_resolved() {
                    Some(wrapped) => {
                        // This is a promise.  Arrange for the `Resolve` message to be sent later.
                        if let Some(exp) = state.exports.borrow_mut().find(export_id) {
                            exp.resolve_op =
                                Self::resolve_exported_promise(state, export_id, wrapped);
                        }
                        descriptor.set_sender_promise(export_id);
                    }
                    None => {
                        descriptor.set_sender_hosted(export_id);
                    }
                }
                Ok(WrittenDescriptor {
                    export: Some(export_id),
                    target: inner,
                })
            }
        }
    }

    fn write_descriptors(
        state: &Rc<Self>,
        cap_table: &[Option<Box<dyn ClientHook>>],
        payload: payload::Builder,
        mut record_target: impl FnMut(Option<Box<dyn ClientHook>>),
    ) -> capnp::Result<Vec<ExportId>> {
        let mut cap_table_builder = payload.init_cap_table(cap_table.len() as u32);
        let mut exports = Vec::new();
        for (idx, value) in cap_table.iter().enumerate() {
            match value {
                Some(cap) => {
                    let described = Self::write_descriptor(
                        state,
                        cap.clone(),
                        cap_table_builder.reborrow().get(idx as u32),
                    )?;
                    if let Some(id) = described.export {
                        exports.push(id);
                    }
                    record_target(Some(described.target));
                }
                None => {
                    cap_table_builder.reborrow().get(idx as u32).set_none(());
                    record_target(None);
                }
            }
        }
        // Releasing temporary capability hooks can disconnect us, including
        // after the last descriptor was written. Do not admit a new question
        // (or return exports that disconnect() has already released).
        match &*state.connection.borrow() {
            Ok(_) => Ok(exports),
            Err(e) => Err(e.clone()),
        }
    }

    fn import(state: &Rc<Self>, import_id: ImportId, is_promise: bool) -> Box<dyn ClientHook> {
        let import_client = {
            match state.imports.borrow_mut().slots.entry(import_id) {
                hash_map::Entry::Occupied(occ) => occ
                    .get()
                    .import_client
                    .upgrade()
                    .expect("dangling ref to import client?"),
                hash_map::Entry::Vacant(v) => {
                    let import_client = ImportClient::new(state, import_id);
                    v.insert(Import::new(&import_client));
                    import_client
                }
            }
        };

        // We just received a copy of this import ID, so the remote refcount has gone up.
        import_client.borrow_mut().add_remote_ref();

        let mut tmp = state.imports.borrow_mut();
        let Some(import) = tmp.slots.get_mut(&import_id) else {
            unreachable!()
        };

        if is_promise {
            // We need to construct a PromiseClient around this import, if we haven't already.
            match &import.app_client {
                Some(c) => {
                    // Use the existing one.
                    Box::new(c.upgrade().expect("dangling client ref?"))
                }
                None => {
                    // Create a promise for this import's resolution.

                    let client: Box<Client<VatId>> = Box::new(import_client.into());
                    let client: Box<dyn ClientHook> = client;

                    // Here the C++ implementation does something like:
                    // ```
                    //   // Make sure the import is not destroyed while this promise exists.
                    //   let promise = promise.attach(client.add_ref());
                    // ```
                    // However, as far as I can tell that is unnecessary, because the
                    // PromiseClient holds `client` until it resolves, after which point
                    // there is no reason to keep the import alive.

                    let client = PromiseClient::new(state, client, Some(import_id));

                    import.promise_client_to_resolve = Some(Rc::downgrade(&client));
                    let client: Box<Client<VatId>> = Box::new(client.into());
                    import.app_client = Some(client.downgrade());
                    client
                }
            }
        } else {
            // Reuse the existing wrapper `Client` if one is still alive,
            // mirroring the promise branch above. Unconditionally creating a
            // new wrapper for an already-imported cap overwrites the
            // `client_downcast_map` entry (keyed by the shared inner
            // `ImportClient` pointer); when the newer wrapper is dropped
            // while an older one is still held by the application, the map's
            // weak reference dies and a later `write_descriptor` of the older
            // wrapper hits `Client::from_ptr() == None`.
            match import.app_client.as_ref().and_then(|c| c.upgrade()) {
                Some(c) => Box::new(c),
                None => {
                    let client: Box<Client<VatId>> = Box::new(import_client.into());
                    import.app_client = Some(client.downgrade());
                    client
                }
            }
        }
    }

    fn receive_cap(
        state: &Rc<Self>,
        descriptor: cap_descriptor::Reader,
    ) -> ::capnp::Result<Option<Box<dyn ClientHook>>> {
        match descriptor.which()? {
            cap_descriptor::None(()) => Ok(None),
            cap_descriptor::SenderHosted(sender_hosted) => {
                Ok(Some(Self::import(state, sender_hosted, false)))
            }
            cap_descriptor::SenderPromise(sender_promise) => {
                Ok(Some(Self::import(state, sender_promise, true)))
            }
            cap_descriptor::ReceiverHosted(receiver_hosted) => {
                let hook = state
                    .exports
                    .borrow_mut()
                    .find(receiver_hosted)
                    .map(|exp| exp.client_hook.add_ref());
                if let Some(hook) = hook {
                    Ok(Some(Client::reflected(state, hook)))
                } else {
                    Ok(Some(broken::new_cap(Error::failed(
                        "invalid 'receiverHosted' export ID".to_string(),
                    ))))
                }
            }
            cap_descriptor::ReceiverAnswer(receiver_answer) => {
                let promised_answer = receiver_answer?;
                let question_id = promised_answer.get_question_id();
                let pipeline = state
                    .answers
                    .borrow()
                    .slots
                    .get(&question_id)
                    .and_then(|answer| answer.pipeline.clone());
                if let Some(pipeline) = pipeline {
                    let ops = to_pipeline_ops(promised_answer.get_transform()?)?;
                    return Ok(Some(Client::reflected(
                        state,
                        pipeline.get_pipelined_cap(&ops),
                    )));
                }
                Ok(Some(broken::new_cap(Error::failed(
                    "invalid 'receiver answer'".to_string(),
                ))))
            }
            cap_descriptor::ThirdPartyHosted(_third_party_hosted) => Err(Error::unimplemented(
                "ThirdPartyHosted caps are not supported.".to_string(),
            )),
        }
    }

    fn receive_caps(
        state: &Rc<Self>,
        cap_table: ::capnp::struct_list::Reader<cap_descriptor::Owned>,
    ) -> ::capnp::Result<Vec<Option<Box<dyn ClientHook>>>> {
        let mut result = Vec::new();
        for idx in 0..cap_table.len() {
            result.push(Self::receive_cap(state, cap_table.get(idx))?);
        }
        Ok(result)
    }
}

enum DisconnectorState {
    New,
    Disconnecting(future::Shared<Promise<(), Error>>),
    Disconnected,
}

/// A `Future` that can be run to disconnect an `RpcSystem`'s ConnectionState and wait for it to be closed.
pub struct Disconnector<VatId>
where
    VatId: 'static,
{
    connection_state: Rc<RefCell<Option<Rc<ConnectionState<VatId>>>>>,
    state: DisconnectorState,
}

impl<VatId> Disconnector<VatId> {
    pub fn new(connection_state: Rc<RefCell<Option<Rc<ConnectionState<VatId>>>>>) -> Self {
        Self {
            connection_state,
            state: DisconnectorState::New,
        }
    }
    fn disconnect(&self) -> Option<future::Shared<Promise<(), Error>>> {
        match *(self.connection_state.borrow()) {
            Some(ref state) => {
                state.disconnect(::capnp::Error::disconnected(
                    "client requested disconnect".to_owned(),
                ));
                state.disconnect_promise.borrow().clone()
            }
            _ => None,
        }
    }
}

impl<VatId> Future for Disconnector<VatId>
where
    VatId: 'static,
{
    type Output = Result<(), capnp::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        let this = &mut *self;
        loop {
            match this.state {
                DisconnectorState::New => {
                    this.state = match this.disconnect() {
                        Some(shutdown_promise) => {
                            DisconnectorState::Disconnecting(shutdown_promise)
                        }
                        None => DisconnectorState::Disconnected,
                    };
                }
                DisconnectorState::Disconnecting(ref mut shutdown_promise) => {
                    let result = futures::ready!(Pin::new(shutdown_promise).poll(cx));
                    this.state = DisconnectorState::Disconnected;
                    return Poll::Ready(result);
                }
                DisconnectorState::Disconnected => return Poll::Ready(Ok(())),
            }
        }
    }
}

struct ResponseState<VatId>
where
    VatId: 'static,
{
    _connection_state: Rc<ConnectionState<VatId>>,
    message: Box<dyn crate::IncomingMessage>,
    cap_table: Vec<Option<Box<dyn ClientHook>>>,
    _question_ref: Rc<RefCell<QuestionRef<VatId>>>,
}

enum ResponseVariant<VatId>
where
    VatId: 'static,
{
    Rpc(ResponseState<VatId>),
    LocallyRedirected(Box<dyn ResultsDoneHook>),
}

struct Response<VatId>
where
    VatId: 'static,
{
    variant: Rc<ResponseVariant<VatId>>,
}

impl<VatId> Response<VatId> {
    fn new(
        connection_state: Rc<ConnectionState<VatId>>,
        question_ref: Rc<RefCell<QuestionRef<VatId>>>,
        message: Box<dyn crate::IncomingMessage>,
        cap_table_array: Vec<Option<Box<dyn ClientHook>>>,
    ) -> Self {
        Self {
            variant: Rc::new(ResponseVariant::Rpc(ResponseState {
                _connection_state: connection_state,
                message,
                cap_table: cap_table_array,
                _question_ref: question_ref,
            })),
        }
    }
    fn redirected(results_done: Box<dyn ResultsDoneHook>) -> Self {
        Self {
            variant: Rc::new(ResponseVariant::LocallyRedirected(results_done)),
        }
    }
}

impl<VatId> Clone for Response<VatId> {
    fn clone(&self) -> Self {
        Self {
            variant: self.variant.clone(),
        }
    }
}

impl<VatId> ResponseHook for Response<VatId> {
    fn get(&self) -> ::capnp::Result<any_pointer::Reader<'_>> {
        match *self.variant {
            ResponseVariant::Rpc(ref state) => {
                match state
                    .message
                    .get_body()?
                    .get_as::<message::Reader>()?
                    .which()?
                {
                    message::Return(Ok(ret)) => match ret.which()? {
                        return_::Results(Ok(mut payload)) => {
                            use ::capnp::traits::Imbue;
                            payload.imbue(&state.cap_table);
                            Ok(payload.get_content())
                        }
                        _ => unreachable!(),
                    },
                    _ => unreachable!(),
                }
            }
            ResponseVariant::LocallyRedirected(ref results_done) => results_done.get(),
        }
    }
}

struct Request<VatId>
where
    VatId: 'static,
{
    connection_state: Rc<ConnectionState<VatId>>,
    target: Client<VatId>,
    message: Box<dyn crate::OutgoingMessage>,
    cap_table: Vec<Option<Box<dyn ClientHook>>>,
}

fn get_call(message: &mut Box<dyn crate::OutgoingMessage>) -> ::capnp::Result<call::Builder<'_>> {
    let message_root: message::Builder = message.get_body()?.get_as()?;
    match message_root.which()? {
        message::Call(call) => call,
        _ => {
            unimplemented!()
        }
    }
}

/// First segment size for a call that has no size hint.
const DEFAULT_CALL_FIRST_SEGMENT_WORDS: u32 = 1024;

/// Upper bound on a size hint, so that a bad hint cannot allocate a huge segment.
pub(crate) const MAX_SIZE_HINT_WORDS: u64 = 1 << 20;

/// Words for one cap table entry: a CapDescriptor, with room for a PromisedAnswer.
const CAP_DESCRIPTOR_WORDS: u32 =
    cap_descriptor::Builder::STRUCT_SIZE.total() + promised_answer::Builder::STRUCT_SIZE.total();

/// Words for the Message and Call around the params: the root pointer, the payload, and a
/// target with room for a promised answer and 16 words of pipeline ops.
const CALL_ENVELOPE_WORDS: u32 = 1
    + message::Builder::STRUCT_SIZE.total()
    + call::Builder::STRUCT_SIZE.total()
    + payload::Builder::STRUCT_SIZE.total()
    + message_target::Builder::STRUCT_SIZE.total()
    + promised_answer::Builder::STRUCT_SIZE.total()
    + 16;

/// Sizes the first segment of a call message so that params matching `size_hint` fit in it,
/// as the C++ implementation does in `firstSegmentSize()`.
fn call_first_segment_words(size_hint: Option<::capnp::MessageSize>) -> u32 {
    size_hint.map_or(DEFAULT_CALL_FIRST_SEGMENT_WORDS, |size| {
        payload_content_words(size) + CALL_ENVELOPE_WORDS
    })
}

/// Words for the hinted params plus the cap table describing their capabilities.
fn payload_content_words(size: ::capnp::MessageSize) -> u32 {
    let cap_count = u64::from(size.cap_count);
    let list_tag_words = u64::from(cap_count > 0);
    let words = size
        .word_count
        .saturating_add(cap_count * u64::from(CAP_DESCRIPTOR_WORDS) + list_tag_words)
        .min(MAX_SIZE_HINT_WORDS);
    // The cap above keeps this in range.
    words as u32
}

/// The size of the params of a request that is being redirected, to hint the replacement.
fn params_size(call_builder: call::Builder<'_>) -> Option<::capnp::MessageSize> {
    call_builder
        .get_params()
        .and_then(|params| params.get_content().target_size())
        .ok()
}

impl<VatId> Request<VatId>
where
    VatId: 'static,
{
    fn new(
        connection_state: Rc<ConnectionState<VatId>>,
        size_hint: Option<::capnp::MessageSize>,
        target: Client<VatId>,
    ) -> ::capnp::Result<Self> {
        let message = connection_state.new_outgoing_message(call_first_segment_words(size_hint))?;
        Ok(Self {
            connection_state,
            target,
            message,
            cap_table: Vec::new(),
        })
    }

    fn init_call(&mut self) -> call::Builder<'_> {
        let message_root: message::Builder = self.message.get_body().unwrap().get_as().unwrap();
        message_root.init_call()
    }

    fn send_internal(
        connection_state: &Rc<ConnectionState<VatId>>,
        mut message: Box<dyn crate::OutgoingMessage>,
        cap_table: &[Option<Box<dyn ClientHook>>],
        is_tail_call: bool,
    ) -> capnp::Result<(
        Rc<RefCell<QuestionRef<VatId>>>,
        Promise<Response<VatId>, Error>,
    )> {
        // Build the cap table.
        let exports = ConnectionState::write_descriptors(
            connection_state,
            cap_table,
            get_call(&mut message).unwrap().get_params().unwrap(),
            drop,
        )?;

        // Init the question table.  Do this after writing descriptors to avoid interference.
        let mut question = Question::<VatId>::new();
        question.is_awaiting_return = true;
        question.param_exports = exports;
        question.is_tail_call = is_tail_call;

        let question_id = connection_state.questions.borrow_mut().push(question);
        {
            let mut call_builder: call::Builder = get_call(&mut message).unwrap();
            // Finish and send.
            call_builder.reborrow().set_question_id(question_id);
            if is_tail_call {
                call_builder.get_send_results_to().set_yourself(());
            }
        }
        let _ = message.send();
        // Make the result promise.
        let (fulfiller, promise) = oneshot::channel::<Promise<Response<VatId>, Error>>();
        let promise = promise.map_err(crate::canceled_to_error).and_then(|x| x);
        let question_ref = Rc::new(RefCell::new(QuestionRef::new(
            connection_state.clone(),
            question_id,
            fulfiller,
        )));

        match connection_state.questions.borrow_mut().slots[question_id as usize] {
            Some(ref mut q) => {
                q.self_ref = Some(Rc::downgrade(&question_ref));
            }
            None => unreachable!(),
        }

        let promise = promise.attach(question_ref.clone());
        let promise2 = Promise::from_future(promise);

        Ok((question_ref, promise2))
    }

    fn send_streaming_internal(
        connection_state: &Rc<ConnectionState<VatId>>,
        mut message: Box<dyn crate::OutgoingMessage>,
        cap_table: &[Option<Box<dyn ClientHook>>],
        flow: Rc<RefCell<Option<Box<dyn crate::FlowController>>>>,
    ) -> Promise<(), Error> {
        // Build the cap table.
        let exports = pry!(ConnectionState::write_descriptors(
            connection_state,
            cap_table,
            get_call(&mut message).unwrap().get_params().unwrap(),
            drop,
        ));

        // Init the question table.  Do this after writing descriptors to avoid interference.
        let mut question = Question::<VatId>::new();
        question.is_awaiting_return = true;
        question.param_exports = exports;
        question.is_tail_call = false;

        let question_id = connection_state.questions.borrow_mut().push(question);
        {
            let mut call_builder: call::Builder = get_call(&mut message).unwrap();
            call_builder.reborrow().set_question_id(question_id);
        }

        // Make the result promise.
        let (fulfiller, promise) = oneshot::channel::<Promise<Response<VatId>, Error>>();
        let promise = promise.map_err(crate::canceled_to_error).and_then(|x| x);
        let question_ref = Rc::new(RefCell::new(QuestionRef::new(
            connection_state.clone(),
            question_id,
            fulfiller,
        )));

        match connection_state.questions.borrow_mut().slots[question_id as usize] {
            Some(ref mut q) => {
                q.self_ref = Some(Rc::downgrade(&question_ref));
            }
            None => unreachable!(),
        }
        let promise = promise.attach(question_ref.clone());

        let mut flow = flow.borrow_mut();
        if flow.is_none() {
            match connection_state.connection.borrow_mut().as_mut() {
                Err(_) => return Promise::err(Error::failed("no connection".into())),
                Ok(connection) => {
                    let (s, p) = connection.new_stream();
                    connection_state.add_task(p);
                    *flow = Some(s);
                }
            };
        }
        let Some(ref mut flow) = *flow else {
            unreachable!()
        };
        flow.send(
            message,
            Promise::from_future(async move {
                let _ = promise.await?;
                Ok(())
            }),
        )
    }
}

impl<VatId> RequestHook for Request<VatId> {
    fn get(&mut self) -> any_pointer::Builder<'_> {
        use ::capnp::traits::ImbueMut;
        let mut builder = get_call(&mut self.message)
            .unwrap()
            .get_params()
            .unwrap()
            .get_content();
        builder.imbue_mut(&mut self.cap_table);
        builder
    }
    fn get_brand<'a>(&self) -> usize {
        self.connection_state.get_brand()
    }
    fn send(self: Box<Self>) -> ::capnp::capability::RemotePromise<any_pointer::Owned> {
        let tmp = *self;
        let Self {
            connection_state,
            target,
            mut message,
            cap_table,
        } = tmp;
        if let Err(e) = &*connection_state.connection.borrow() {
            // Connection is broken.
            return ::capnp::capability::RemotePromise {
                promise: Promise::err(e.clone()),
                pipeline: any_pointer::Pipeline::new(Box::new(broken::Pipeline::new(e.clone()))),
            };
        }
        let write_target_result = {
            let call_builder: call::Builder = get_call(&mut message).unwrap();
            target.write_target(call_builder.get_target().unwrap())
        };
        if let Some(redirect) = write_target_result {
            // Whoops, this capability has been redirected while we were building the request!
            // We'll have to make a new request and do a copy.  Ick.
            let mut call_builder: call::Builder = get_call(&mut message).unwrap();
            let mut replacement = redirect.new_call(
                call_builder.reborrow().get_interface_id(),
                call_builder.reborrow().get_method_id(),
                params_size(call_builder.reborrow()),
            );

            replacement
                .set(
                    call_builder
                        .get_params()
                        .unwrap()
                        .get_content()
                        .into_reader(),
                )
                .unwrap();
            return replacement.send();
        }
        let (question_ref, promise) =
            match Self::send_internal(&connection_state, message, &cap_table, false) {
                Ok(result) => result,
                Err(e) => {
                    return ::capnp::capability::RemotePromise {
                        promise: Promise::err(e.clone()),
                        pipeline: any_pointer::Pipeline::new(Box::new(broken::Pipeline::new(e))),
                    };
                }
            };
        let forked_promise1 = promise.shared();
        let forked_promise2 = forked_promise1.clone();

        // The pipeline must get notified of resolution before the app does to maintain ordering.
        let pipeline = Pipeline::new(
            &connection_state,
            question_ref,
            Some(Promise::from_future(forked_promise1)),
        );

        let resolved = pipeline.when_resolved();

        let forked_promise2 = resolved.map(|_| Ok(())).and_then(|()| forked_promise2);

        let app_promise = Promise::from_future(
            forked_promise2
                .map_ok(|response| ::capnp::capability::Response::new(Box::new(response))),
        );

        ::capnp::capability::RemotePromise {
            promise: app_promise,
            pipeline: any_pointer::Pipeline::new(Box::new(pipeline)),
        }
    }
    fn send_streaming(self: Box<Self>) -> Promise<(), Error> {
        let tmp = *self;
        let Self {
            connection_state,
            target,
            mut message,
            cap_table,
        } = tmp;
        if let Err(e) = &*connection_state.connection.borrow() {
            // Connection is broken.
            return Promise::err(e.clone());
        }
        let write_target_result = {
            let call_builder: call::Builder = get_call(&mut message).unwrap();
            target.write_target(call_builder.get_target().unwrap())
        };
        if let Some(redirect) = write_target_result {
            // Whoops, this capability has been redirected while we were building the request!
            // We'll have to make a new request and do a copy.  Ick.
            let mut call_builder: call::Builder = get_call(&mut message).unwrap();
            let mut replacement = redirect.new_call(
                call_builder.reborrow().get_interface_id(),
                call_builder.reborrow().get_method_id(),
                params_size(call_builder.reborrow()),
            );

            replacement
                .set(
                    call_builder
                        .get_params()
                        .unwrap()
                        .get_content()
                        .into_reader(),
                )
                .unwrap();
            return replacement.hook.send_streaming();
        }
        Self::send_streaming_internal(
            &connection_state,
            message,
            &cap_table,
            target.flow_controller,
        )
    }
    fn tail_send(self: Box<Self>) -> Option<(u32, Promise<(), Error>, Box<dyn PipelineHook>)> {
        let tmp = *self;
        let Self {
            connection_state,
            target,
            mut message,
            cap_table,
        } = tmp;

        if connection_state.connection.borrow().is_err() {
            // Disconnected; fall back to a regular send() which will fail appropriately.
            return None;
        }

        let write_target_result = {
            let call_builder: crate::rpc_capnp::call::Builder = get_call(&mut message).unwrap();
            target.write_target(call_builder.get_target().unwrap())
        };

        let (question_ref, promise) = match write_target_result {
            Some(_redirect) => {
                return None;
            }
            None => Self::send_internal(&connection_state, message, &cap_table, true).ok()?,
        };

        let promise = promise.map_ok(|_response| {
            // Response should be null if `Return` handling code is correct.

            unimplemented!()
        });

        let question_id = question_ref.borrow().id;
        let pipeline = Pipeline::never_done(connection_state, question_ref);

        Some((
            question_id,
            Promise::from_future(promise),
            Box::new(pipeline),
        ))
    }
}

enum PipelineVariant<VatId>
where
    VatId: 'static,
{
    Waiting(Rc<RefCell<QuestionRef<VatId>>>),
    Resolved(Response<VatId>),
    Broken(Error),
}

struct PipelineState<VatId>
where
    VatId: 'static,
{
    variant: PipelineVariant<VatId>,
    redirect_later: Option<RefCell<futures::future::Shared<Promise<Response<VatId>, Error>>>>,
    connection_state: Rc<ConnectionState<VatId>>,

    #[allow(dead_code)]
    resolve_self_promise: Promise<(), Error>,

    promise_clients_to_resolve: RefCell<
        crate::sender_queue::SenderQueue<
            (Weak<RefCell<PromiseClient<VatId>>>, Vec<PipelineOp>),
            (),
        >,
    >,
    resolution_waiters: crate::sender_queue::SenderQueue<(), ()>,
}

impl<VatId> PipelineState<VatId>
where
    VatId: 'static,
{
    fn resolve(state: &Rc<RefCell<Self>>, response: Result<Response<VatId>, Error>) {
        let to_resolve = {
            let tmp = state.borrow();
            tmp.promise_clients_to_resolve.borrow_mut().drain()
        };
        for ((c, ops), _) in to_resolve {
            let resolved = match response.clone() {
                Ok(v) => match v.get() {
                    Ok(x) => x.get_pipelined_cap(&ops),
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            if let Some(c) = c.upgrade() {
                c.borrow_mut().resolve(resolved);
            }
        }

        let new_variant = match response {
            Ok(r) => PipelineVariant::Resolved(r),
            Err(e) => PipelineVariant::Broken(e),
        };
        let _old_variant = mem::replace(&mut state.borrow_mut().variant, new_variant);

        let waiters = state.borrow_mut().resolution_waiters.drain();
        for (_, waiter) in waiters {
            let _ = waiter.send(());
        }
    }
}

struct Pipeline<VatId>
where
    VatId: 'static,
{
    state: Rc<RefCell<PipelineState<VatId>>>,
}

impl<VatId> Pipeline<VatId> {
    fn new(
        connection_state: &Rc<ConnectionState<VatId>>,
        question_ref: Rc<RefCell<QuestionRef<VatId>>>,
        redirect_later: Option<Promise<Response<VatId>, ::capnp::Error>>,
    ) -> Self {
        let state = Rc::new(RefCell::new(PipelineState {
            variant: PipelineVariant::Waiting(question_ref),
            connection_state: connection_state.clone(),
            redirect_later: None,
            resolve_self_promise: Promise::from_future(future::pending()),
            promise_clients_to_resolve: RefCell::new(crate::sender_queue::SenderQueue::new()),
            resolution_waiters: crate::sender_queue::SenderQueue::new(),
        }));
        if let Some(redirect_later_promise) = redirect_later {
            let fork = redirect_later_promise.shared();
            let this = Rc::downgrade(&state);
            let resolve_self_promise =
                connection_state.eagerly_evaluate(fork.clone().then(move |response| {
                    let Some(state) = this.upgrade() else {
                        return Promise::err(Error::failed("dangling reference to this".into()));
                    };
                    PipelineState::resolve(&state, response);
                    Promise::ok(())
                }));

            state.borrow_mut().resolve_self_promise = resolve_self_promise;
            state.borrow_mut().redirect_later = Some(RefCell::new(fork));
        }
        Self { state }
    }

    fn when_resolved(&self) -> Promise<(), Error> {
        self.state.borrow_mut().resolution_waiters.push(())
    }

    fn never_done(
        connection_state: Rc<ConnectionState<VatId>>,
        question_ref: Rc<RefCell<QuestionRef<VatId>>>,
    ) -> Self {
        let state = Rc::new(RefCell::new(PipelineState {
            variant: PipelineVariant::Waiting(question_ref),
            connection_state,
            redirect_later: None,
            resolve_self_promise: Promise::from_future(future::pending()),
            promise_clients_to_resolve: RefCell::new(crate::sender_queue::SenderQueue::new()),
            resolution_waiters: crate::sender_queue::SenderQueue::new(),
        }));

        Self { state }
    }
}

impl<VatId> PipelineHook for Pipeline<VatId> {
    fn add_ref(&self) -> Box<dyn PipelineHook> {
        Box::new(Self {
            state: self.state.clone(),
        })
    }
    fn get_pipelined_cap(&self, ops: &[PipelineOp]) -> Box<dyn ClientHook> {
        self.get_pipelined_cap_move(ops.into())
    }
    fn get_pipelined_cap_move(&self, ops: Vec<PipelineOp>) -> Box<dyn ClientHook> {
        match *self.state.borrow() {
            PipelineState {
                variant: PipelineVariant::Waiting(ref question_ref),
                ref connection_state,
                ref redirect_later,
                ref promise_clients_to_resolve,
                ..
            } => {
                // Wrap a PipelineClient in a PromiseClient.
                let pipeline_client =
                    PipelineClient::new(connection_state, question_ref.clone(), ops.clone());

                match redirect_later {
                    Some(_r) => {
                        let client: Client<VatId> = pipeline_client.into();
                        let promise_client =
                            PromiseClient::new(connection_state, Box::new(client), None);
                        promise_clients_to_resolve
                            .borrow_mut()
                            .push_detach((Rc::downgrade(&promise_client), ops));
                        let result: Client<VatId> = promise_client.into();
                        Box::new(result)
                    }
                    None => {
                        // Oh, this pipeline will never get redirected, so just return the PipelineClient.
                        let client: Client<VatId> = pipeline_client.into();
                        Box::new(client)
                    }
                }
            }
            PipelineState {
                variant: PipelineVariant::Resolved(ref response),
                ..
            } => response.get().unwrap().get_pipelined_cap(&ops[..]).unwrap(),
            PipelineState {
                variant: PipelineVariant::Broken(ref e),
                ..
            } => broken::new_cap(e.clone()),
        }
    }
}

pub(crate) struct Params {
    request: Box<dyn crate::IncomingMessage>,
    cap_table: Vec<Option<Box<dyn ClientHook>>>,
}

impl Params {
    fn new(
        request: Box<dyn crate::IncomingMessage>,
        cap_table: Vec<Option<Box<dyn ClientHook>>>,
    ) -> Self {
        Self { request, cap_table }
    }
}

impl ParamsHook for Params {
    fn get(&self) -> ::capnp::Result<any_pointer::Reader<'_>> {
        let root: message::Reader = self.request.get_body()?.get_as()?;
        let message::Call(call) = root.which()? else {
            unreachable!()
        };
        use ::capnp::traits::Imbue;
        let mut content = call?.get_params()?.get_content();
        content.imbue(&self.cap_table);
        Ok(content)
    }
}

enum ResultsVariant {
    Rpc(
        Box<dyn crate::OutgoingMessage>,
        Vec<Option<Box<dyn ClientHook>>>,
    ),
    LocallyRedirected(
        ::capnp::message::Builder<::capnp::message::HeapAllocator>,
        Vec<Option<Box<dyn ClientHook>>>,
    ),
}

/// Decides which `Return` a call sends and who removes the call from the answer table.
/// This is the `Return`/`Finish` state machine of `RpcCallContext` in capnproto-c++.
struct CallContext<VatId>
where
    VatId: 'static,
{
    connection_state: Rc<ConnectionState<VatId>>,
    answer_id: AnswerId,
    redirect_results: bool,

    /// True once some path has taken responsibility for the `Return`.
    response_sent: Cell<bool>,

    /// True if a `Finish` message has been received OR we sent a `Return` with `noFinishNeeded`.
    /// In either case, it is our responsibility to clean up the answer table.
    received_finish: Cell<bool>,
}

impl<VatId> CallContext<VatId>
where
    VatId: 'static,
{
    fn new(
        connection_state: &Rc<ConnectionState<VatId>>,
        answer_id: AnswerId,
        redirect_results: bool,
    ) -> Rc<Self> {
        Rc::new(Self {
            connection_state: connection_state.clone(),
            answer_id,
            redirect_results,
            response_sent: Cell::new(false),
            received_finish: Cell::new(false),
        })
    }

    /// Called when a `Finish` message is received while this object still exists.
    fn finish(&self) {
        self.received_finish.set(true);
    }

    /// Whoever calls this first (and receives true) MUST call `cleanup_answer_table()`.
    /// If nobody else does, the destructor will.
    fn is_first_responder(&self) -> bool {
        !self.response_sent.replace(true)
    }

    /// Sends a `Return` whose body is written by `fill`. Sends nothing if the connection
    /// is broken.
    fn send_return(&self, first_segment_words: u32, fill: impl FnOnce(return_::Builder)) {
        let Ok(mut message) = self
            .connection_state
            .new_outgoing_message(first_segment_words)
        else {
            return;
        };
        let Ok(body) = message.get_body() else {
            return;
        };
        let mut ret = body.init_as::<message::Builder>().init_return();
        ret.set_answer_id(self.answer_id);
        ret.set_release_param_caps(false);
        fill(ret);
        let _ = message.send();
    }

    fn send_error_return(&self, error: &Error) {
        if self.is_first_responder() {
            self.error_return(error);
        }
    }

    /// Sends an exception `Return` on behalf of a caller that is already the first responder.
    fn error_return(&self, error: &Error) {
        {
            // Note that even though the response contains no capabilities, we don't want to set
            // `noFinishNeeded` here because if any pipelined calls were made, we want them to
            // fail with the correct exception.
            self.send_return(50, |ret| from_error(error, ret.init_exception())); // XXX size hint

            // Do not allow releasing the pipeline because we want pipelined calls to propagate
            // the exception.
            self.cleanup_answer_table(Vec::new(), false);
        }
    }

    fn send_redirect_return(&self) {
        if self.is_first_responder() {
            self.send_return(10, |mut ret| ret.set_results_sent_elsewhere(()));
            self.cleanup_answer_table(Vec::new(), false);
        }
    }

    /// Removes the reference to this context from the answer table, or the whole entry if
    /// that has become our job.
    fn cleanup_answer_table(&self, result_exports: Vec<ExportId>, should_free_pipeline: bool) {
        // Delay release of these things until the answer table is no longer borrowed, because
        // their destructors can modify the table.
        let mut answer_to_release = None;
        let mut pipeline_to_release = None;
        {
            let answers_slots = &mut self.connection_state.answers.borrow_mut().slots;
            let hash_map::Entry::Occupied(mut entry) = answers_slots.entry(self.answer_id) else {
                return;
            };
            if self.received_finish.get() {
                // Already received `Finish` so it's our job to erase the table entry. We
                // shouldn't have sent results if canceled, so we shouldn't have an export list
                // to deal with.
                debug_assert!(result_exports.is_empty());
                answer_to_release = Some(entry.remove());
            } else {
                // We just have to null out call_context and set the exports.
                let answer = entry.get_mut();
                answer.call_context = None;
                answer.result_exports = result_exports;
                if should_free_pipeline {
                    // We can free the pipeline early, because we know all pipeline calls are
                    // invalid.
                    pipeline_to_release = answer.pipeline.take();
                }
            }
        }
        drop(pipeline_to_release);
        drop(answer_to_release);
    }
}

impl<VatId> Drop for CallContext<VatId>
where
    VatId: 'static,
{
    fn drop(&mut self) {
        if self.is_first_responder() {
            // We haven't sent a return yet, so we must have been canceled.
            if self.redirect_results {
                // The reason we haven't sent a return is because the results were sent
                // somewhere else. The pipeline could still be valid and in use.
                self.send_return(10, |mut ret| ret.set_results_sent_elsewhere(()));
                self.cleanup_answer_table(Vec::new(), false);
            } else {
                self.send_return(10, |mut ret| ret.set_canceled(()));
                self.cleanup_answer_table(Vec::new(), true);
            }
        }
    }
}

struct ResultsInner<VatId>
where
    VatId: 'static,
{
    context: Rc<CallContext<VatId>>,
    variant: Option<ResultsVariant>,
    pipeline_sender: Option<queued::PipelineInnerSender>,
}

impl<VatId> ResultsInner<VatId>
where
    VatId: 'static,
{
    fn ensure_initialized(&mut self) {
        let answer_id = self.context.answer_id;
        if self.variant.is_none() {
            match (
                self.context.redirect_results,
                self.context
                    .connection_state
                    .connection
                    .borrow_mut()
                    .as_mut(),
            ) {
                (false, Ok(c)) => {
                    let mut message = c.new_outgoing_message(100); // size hint?

                    {
                        let root: message::Builder = message.get_body().unwrap().init_as();
                        let mut ret = root.init_return();
                        ret.set_answer_id(answer_id);
                        ret.set_release_param_caps(false);
                    }
                    self.variant = Some(ResultsVariant::Rpc(message, Vec::new()));
                }
                _ => {
                    self.variant = Some(ResultsVariant::LocallyRedirected(
                        ::capnp::message::Builder::new_default(),
                        Vec::new(),
                    ));
                }
            }
        }
    }
}

// This takes the place of both RpcCallContext and RpcServerResponse in capnproto-c++.
pub(crate) struct Results<VatId>
where
    VatId: 'static,
{
    inner: Option<ResultsInner<VatId>>,
    results_done_fulfiller: Option<oneshot::Sender<ResultsInner<VatId>>>,
}

impl<VatId> Results<VatId>
where
    VatId: 'static,
{
    fn new(
        context: Rc<CallContext<VatId>>,
        fulfiller: oneshot::Sender<ResultsInner<VatId>>,
        pipeline_sender: Option<queued::PipelineInnerSender>,
    ) -> Self {
        Self {
            inner: Some(ResultsInner {
                context,
                variant: None,
                pipeline_sender,
            }),
            results_done_fulfiller: Some(fulfiller),
        }
    }
}

impl<VatId> Drop for Results<VatId> {
    fn drop(&mut self) {
        match (self.inner.take(), self.results_done_fulfiller.take()) {
            (Some(inner), Some(fulfiller)) => {
                let _ = fulfiller.send(inner);
            }
            (None, None) => (),
            _ => unreachable!(),
        }
    }
}

impl<VatId> ResultsHook for Results<VatId> {
    fn get(&mut self) -> ::capnp::Result<any_pointer::Builder<'_>> {
        use ::capnp::traits::ImbueMut;
        let Some(ref mut inner) = self.inner else {
            unreachable!();
        };
        inner.ensure_initialized();
        match inner.variant {
            None => unreachable!(),
            Some(ResultsVariant::Rpc(ref mut message, ref mut cap_table)) => {
                let root: message::Builder = message.get_body()?.get_as()?;
                let message::Return(ret) = root.which()? else {
                    unreachable!();
                };
                let return_::Results(payload) = ret?.which()? else {
                    unreachable!()
                };
                let mut content = payload?.get_content();
                content.imbue_mut(cap_table);
                Ok(content)
            }
            Some(ResultsVariant::LocallyRedirected(ref mut message, ref mut cap_table)) => {
                let mut result: any_pointer::Builder = message.get_root()?;
                result.imbue_mut(cap_table);
                Ok(result)
            }
        }
    }

    fn set_pipeline(&mut self) -> ::capnp::Result<()> {
        use ::capnp::traits::ImbueMut;
        let root = self.get()?;
        let size = root.target_size()?;
        let mut message2 = capnp::message::Builder::new(
            capnp::message::HeapAllocator::new().first_segment_words(size.word_count as u32 + 1),
        );
        let mut root2: capnp::any_pointer::Builder = message2.init_root();
        let mut cap_table2 = vec![];
        root2.imbue_mut(&mut cap_table2);
        root2.set_as(root.into_reader())?;
        let hook =
            Box::new(local::ResultsDone::new(message2, cap_table2)) as Box<dyn ResultsDoneHook>;
        let Some(ref mut inner) = self.inner else {
            unreachable!();
        };
        let Some(sender) = inner.pipeline_sender.take() else {
            return Err(Error::failed("set_pipeline() called twice".into()));
        };
        sender.complete(Box::new(local::Pipeline::new(hook)));
        Ok(())
    }

    fn tail_call(self: Box<Self>, _request: Box<dyn RequestHook>) -> Promise<(), Error> {
        unimplemented!()
    }

    fn direct_tail_call(
        mut self: Box<Self>,
        request: Box<dyn RequestHook>,
    ) -> (Promise<(), Error>, Box<dyn PipelineHook>) {
        match (self.inner.take(), self.results_done_fulfiller.take()) {
            (Some(inner), Some(fulfiller)) => {
                let state = inner.context.connection_state.clone();
                if request.get_brand() == state.get_brand() && !inner.context.redirect_results {
                    // The tail call is headed towards the peer that called us in the first place, so we can
                    // optimize out the return trip.
                    if let Some((question_id, promise, pipeline)) = request.tail_send() {
                        if inner.context.is_first_responder() {
                            inner.context.send_return(100, |mut ret| {
                                ret.set_take_from_other_question(question_id)
                            }); // size hint?
                            inner.context.cleanup_answer_table(Vec::new(), false);
                        }

                        let _ = fulfiller.send(inner); // ??
                        return (promise, pipeline);
                    }
                    unimplemented!()
                } else {
                    unimplemented!()
                }
            }
            _ => {
                unreachable!();
            }
        }
    }

    fn allow_cancellation(&self) {
        unimplemented!()
    }
}

enum ResultsDoneVariant {
    Rpc(
        Rc<::capnp::message::Builder<::capnp::message::HeapAllocator>>,
        Vec<Option<Box<dyn ClientHook>>>,
    ),
    LocallyRedirected(
        ::capnp::message::Builder<::capnp::message::HeapAllocator>,
        Vec<Option<Box<dyn ClientHook>>>,
    ),
}

struct ResultsDone {
    inner: Rc<ResultsDoneVariant>,
}

impl ResultsDone {
    fn from_results_inner<VatId>(
        results_inner: Result<ResultsInner<VatId>, Error>,
        call_status: Result<(), Error>,
        pipeline_sender: queued::PipelineInnerSender,
    ) -> Result<Box<dyn ResultsDoneHook>, Error>
    where
        VatId: 'static,
    {
        match results_inner {
            Err(e) => {
                pipeline_sender.complete(Box::new(crate::broken::Pipeline::new(e.clone())));
                Err(e)
            }
            Ok(mut results_inner) => {
                results_inner.ensure_initialized();
                let early_pipeline = results_inner.pipeline_sender.is_none();
                // If nothing below responds, dropping `context` at the end of this function
                // sends the `Return`: `canceled`, or `resultsSentElsewhere` for a redirected call.
                let ResultsInner {
                    context, variant, ..
                } = results_inner;
                let connection_state = &context.connection_state;
                let answer_id = context.answer_id;
                match variant {
                    None => unreachable!(),
                    Some(ResultsVariant::Rpc(mut message, cap_table)) => {
                        if let Err(e) = call_status {
                            context.send_error_return(&e);
                            pipeline_sender
                                .complete(Box::new(crate::broken::Pipeline::new(e.clone())));
                            return Err(e);
                        }

                        // Avoid sending results if canceled so that we don't have to figure out
                        // whether or not `releaseResultCaps` was set in the already-received
                        // `Finish`.
                        if context.received_finish.get() || !context.is_first_responder() {
                            let hook = Box::new(Self::rpc(Rc::new(message.take()), cap_table))
                                as Box<dyn ResultsDoneHook>;
                            pipeline_sender.complete(Box::new(local::Pipeline::new(hook.clone())));
                            return Ok(hook);
                        }

                        let mut targets = Vec::with_capacity(cap_table.len());
                        let written = (|| {
                            let root: message::Builder = message.get_body()?.get_as()?;
                            let message::Return(Ok(mut ret)) = root.which()? else {
                                unreachable!()
                            };
                            if cap_table.is_empty() {
                                ret.set_no_finish_needed(true);
                            }
                            let crate::rpc_capnp::return_::Results(Ok(payload)) = ret.which()?
                            else {
                                unreachable!()
                            };
                            ConnectionState::write_descriptors(
                                connection_state,
                                &cap_table,
                                payload,
                                |target| targets.push(target),
                            )
                        })();
                        let exports = match written {
                            Ok(exports) => exports,
                            Err(e) => {
                                // The results cannot be sent. Report the failure instead.
                                context.error_return(&e);
                                pipeline_sender
                                    .complete(Box::new(crate::broken::Pipeline::new(e.clone())));
                                return Err(e);
                            }
                        };
                        if cap_table.is_empty() {
                            // Tell ourselves that a finish was already received, so that
                            // `cleanup_answer_table()` removes the answer table entry.
                            context.received_finish.set(true);
                        }

                        let (_promise, m) = message.send();
                        // With no caps in the results, the pipeline is irrelevant.
                        context.cleanup_answer_table(exports, cap_table.is_empty());
                        let hook =
                            Box::new(Self::rpc(m.clone(), targets)) as Box<dyn ResultsDoneHook>;
                        if early_pipeline {
                            let mut answers = connection_state.answers.borrow_mut();
                            if let Some(answer) = answers.slots.get_mut(&answer_id) {
                                if let Some(ref mut pipeline) = answer.pipeline {
                                    let returned = Box::new(Self::rpc(m, cap_table));
                                    let post_return = PostReturnPipeline::new(
                                        pipeline.add_ref(),
                                        returned,
                                        hook.clone(),
                                    );
                                    *pipeline = Box::new(post_return);
                                }
                            }
                        }
                        pipeline_sender.complete(Box::new(local::Pipeline::new(hook.clone())));
                        Ok(hook)
                    }
                    Some(ResultsVariant::LocallyRedirected(results_done, cap_table)) => {
                        if let Err(error) = call_status {
                            pipeline_sender
                                .complete(Box::new(broken::Pipeline::new(error.clone())));
                            return Err(error);
                        }
                        let cap_table = cap_table
                            .into_iter()
                            .map(|cap| cap.map(|cap| Client::reflected(connection_state, cap)))
                            .collect();
                        let hook = Box::new(Self::redirected(results_done, cap_table))
                            as Box<dyn ResultsDoneHook>;
                        pipeline_sender
                            .complete(Box::new(crate::local::Pipeline::new(hook.clone())));
                        Ok(hook)
                    }
                }
            }
        }
    }

    fn rpc(
        message: Rc<::capnp::message::Builder<::capnp::message::HeapAllocator>>,
        cap_table: Vec<Option<Box<dyn ClientHook>>>,
    ) -> Self {
        Self {
            inner: Rc::new(ResultsDoneVariant::Rpc(message, cap_table)),
        }
    }

    fn redirected(
        message: ::capnp::message::Builder<::capnp::message::HeapAllocator>,
        cap_table: Vec<Option<Box<dyn ClientHook>>>,
    ) -> Self {
        Self {
            inner: Rc::new(ResultsDoneVariant::LocallyRedirected(message, cap_table)),
        }
    }
}

impl ResultsDoneHook for ResultsDone {
    fn add_ref(&self) -> Box<dyn ResultsDoneHook> {
        Box::new(Self {
            inner: self.inner.clone(),
        })
    }
    fn get(&self) -> ::capnp::Result<any_pointer::Reader<'_>> {
        use ::capnp::traits::Imbue;
        match *self.inner {
            ResultsDoneVariant::Rpc(ref message, ref cap_table) => {
                let root: message::Reader = message.get_root_as_reader()?;
                let message::Return(ret) = root.which()? else {
                    unreachable!();
                };
                let crate::rpc_capnp::return_::Results(payload) = ret?.which()? else {
                    unreachable!();
                };
                let mut content = payload?.get_content();
                content.imbue(cap_table);
                Ok(content)
            }
            ResultsDoneVariant::LocallyRedirected(ref message, ref cap_table) => {
                let mut result: any_pointer::Reader = message.get_root_as_reader()?;
                result.imbue(cap_table);
                Ok(result)
            }
        }
    }
}

enum ClientVariant<VatId>
where
    VatId: 'static,
{
    Import(Rc<RefCell<ImportClient<VatId>>>),
    Pipeline(Rc<RefCell<PipelineClient<VatId>>>),
    Promise(Rc<RefCell<PromiseClient<VatId>>>),
    Reflected(Rc<ReflectedClient<VatId>>),
}

struct Client<VatId>
where
    VatId: 'static,
{
    connection_state: Rc<ConnectionState<VatId>>,
    variant: ClientVariant<VatId>,
    flow_controller: Rc<RefCell<Option<Box<dyn crate::FlowController>>>>,
}

enum WeakClientVariant<VatId>
where
    VatId: 'static,
{
    Import(Weak<RefCell<ImportClient<VatId>>>),
    Pipeline(Weak<RefCell<PipelineClient<VatId>>>),
    Promise(Weak<RefCell<PromiseClient<VatId>>>),
    Reflected(Weak<ReflectedClient<VatId>>),
}

struct WeakClient<VatId>
where
    VatId: 'static,
{
    connection_state: Weak<ConnectionState<VatId>>,
    variant: WeakClientVariant<VatId>,
    flow_controller: Weak<RefCell<Option<Box<dyn crate::FlowController>>>>,
}

impl<VatId> WeakClient<VatId>
where
    VatId: 'static,
{
    fn upgrade(&self) -> Option<Client<VatId>> {
        let variant = match &self.variant {
            WeakClientVariant::Import(ic) => ClientVariant::Import(ic.upgrade()?),
            WeakClientVariant::Pipeline(pc) => ClientVariant::Pipeline(pc.upgrade()?),
            WeakClientVariant::Promise(pc) => ClientVariant::Promise(pc.upgrade()?),
            WeakClientVariant::Reflected(rc) => ClientVariant::Reflected(rc.upgrade()?),
        };
        let connection_state = self.connection_state.upgrade()?;
        let flow_controller = self.flow_controller.upgrade()?;
        Some(Client {
            connection_state,
            variant,
            flow_controller,
        })
    }
}

// A receiverHosted or receiverAnswer descriptor can refer back over the same
// connection. Keep that origin on this reference only: a senderHosted descriptor
// for the very same import still describes a direct path.
struct ReflectedClient<VatId: 'static> {
    inner: Client<VatId>,
}

impl<VatId> Drop for ReflectedClient<VatId> {
    fn drop(&mut self) {
        assert!(
            self.inner
                .connection_state
                .client_downcast_map
                .borrow_mut()
                .remove(&(self as *const _ as usize))
                .is_some()
        );
    }
}

struct ImportClient<VatId>
where
    VatId: 'static,
{
    connection_state: Rc<ConnectionState<VatId>>,
    import_id: ImportId,

    /// Number of times we've received this import from the peer.
    remote_ref_count: u32,
}

impl<VatId> Drop for ImportClient<VatId> {
    fn drop(&mut self) {
        let connection_state = self.connection_state.clone();

        assert!(
            connection_state
                .client_downcast_map
                .borrow_mut()
                .remove(&((self) as *const _ as usize))
                .is_some()
        );

        // Remove the corresponding entry of the imports table.
        // Note: the C++ implementation checks here pointer equality between self and
        // the entry in the imports table, but as far as I can tell the check should
        // always pass because of how we construct ImportClient in import().
        connection_state
            .imports
            .borrow_mut()
            .slots
            .remove(&self.import_id);

        // Send a message releasing our remote references.
        let mut tmp = connection_state.connection.borrow_mut();
        if let (true, Ok(c)) = (self.remote_ref_count > 0, tmp.as_mut()) {
            let mut message = c.new_outgoing_message(10);
            {
                let root: message::Builder = message.get_body().unwrap().init_as();
                let mut release = root.init_release();
                release.set_id(self.import_id);
                release.set_reference_count(self.remote_ref_count);
            }
            let _ = message.send();
        }
    }
}

impl<VatId> ImportClient<VatId>
where
    VatId: 'static,
{
    fn new(
        connection_state: &Rc<ConnectionState<VatId>>,
        import_id: ImportId,
    ) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            connection_state: connection_state.clone(),
            import_id,
            remote_ref_count: 0,
        }))
    }

    fn add_remote_ref(&mut self) {
        self.remote_ref_count += 1;
    }
}

impl<VatId> From<Rc<RefCell<ImportClient<VatId>>>> for Client<VatId> {
    fn from(client: Rc<RefCell<ImportClient<VatId>>>) -> Self {
        let connection_state = client.borrow().connection_state.clone();
        Self::new(&connection_state, ClientVariant::Import(client))
    }
}

/// A `ClientHook` representing a pipelined promise.  Always wrapped in `PromiseClient`.
struct PipelineClient<VatId>
where
    VatId: 'static,
{
    connection_state: Rc<ConnectionState<VatId>>,
    question_ref: Rc<RefCell<QuestionRef<VatId>>>,
    ops: Vec<PipelineOp>,
}

impl<VatId> PipelineClient<VatId>
where
    VatId: 'static,
{
    fn new(
        connection_state: &Rc<ConnectionState<VatId>>,
        question_ref: Rc<RefCell<QuestionRef<VatId>>>,
        ops: Vec<PipelineOp>,
    ) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            connection_state: connection_state.clone(),
            question_ref,
            ops,
        }))
    }
}

impl<VatId> From<Rc<RefCell<PipelineClient<VatId>>>> for Client<VatId> {
    fn from(client: Rc<RefCell<PipelineClient<VatId>>>) -> Self {
        let connection_state = client.borrow().connection_state.clone();
        Self::new(&connection_state, ClientVariant::Pipeline(client))
    }
}

impl<VatId> Drop for PipelineClient<VatId> {
    fn drop(&mut self) {
        assert!(
            self.connection_state
                .client_downcast_map
                .borrow_mut()
                .remove(&((self) as *const _ as usize))
                .is_some()
        );
    }
}

/// A `ClientHook` that initially wraps one client and then, later on, redirects
/// to some other client.
struct PromiseClient<VatId>
where
    VatId: 'static,
{
    connection_state: Rc<ConnectionState<VatId>>,
    is_resolved: bool,
    // Whether this promise was rejected. Calls to it fail in any order, and the
    // peer has nothing to reflect a loopback from.
    is_broken: bool,
    cap: Box<dyn ClientHook>,
    import_id: Option<ImportId>,
    received_call: bool,
    resolution_waiters: crate::sender_queue::SenderQueue<(), Box<dyn ClientHook>>,
}

impl<VatId> PromiseClient<VatId> {
    fn new(
        connection_state: &Rc<ConnectionState<VatId>>,
        initial: Box<dyn ClientHook>,
        import_id: Option<ImportId>,
    ) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            connection_state: connection_state.clone(),
            is_resolved: false,
            is_broken: false,
            cap: initial,
            import_id,
            received_call: false,
            resolution_waiters: crate::sender_queue::SenderQueue::new(),
        }))
    }

    fn resolve(&mut self, replacement: Result<Box<dyn ClientHook>, Error>) {
        let (mut replacement, is_error) = match replacement {
            Ok(v) => (v, false),
            Err(e) => (broken::new_cap(e), true),
        };
        let connection_state = self.connection_state.clone();
        let is_connected = connection_state.connection.borrow().is_ok();
        let needs_embargo = self.received_call && !is_error && is_connected && {
            replacement.get_brand() != connection_state.get_brand()
                || Client::from_ptr(replacement.get_ptr(), &connection_state)
                    .is_some_and(|client| client.promise_resolved_to_this())
        };
        if needs_embargo {
            // Earlier calls might still be coming back through the peer. Wait
            // for its loopback before sending calls along the shortened path.
            let (fulfiller, promise) = oneshot::channel::<Result<(), Error>>();
            let promise = promise
                .map_err(crate::canceled_to_error)
                .and_then(future::ready);
            let embargo = Embargo::new(fulfiller);
            let embargo_id = connection_state.embargoes.borrow_mut().push(embargo);

            let mut message = connection_state
                .new_outgoing_message(50)
                .expect("no connection?"); // XXX size hint
            {
                let root: message::Builder = message.get_body().unwrap().init_as();
                let mut disembargo = root.init_disembargo();
                disembargo
                    .reborrow()
                    .init_context()
                    .set_sender_loopback(embargo_id);
                let target = disembargo.init_target();

                let redirect = connection_state.write_target(&*self.cap, target);
                if redirect.is_some() {
                    panic!("Original promise target should always be from this RPC connection.")
                }
            }

            // Make a promise which resolves to `replacement` as soon as the `Disembargo` comes back.
            let embargo_promise = promise.map_ok(move |()| replacement);

            let mut queued_client = queued::Client::new(None);
            let weak_queued = Rc::downgrade(&queued_client.inner);

            queued_client.drive(embargo_promise.then(move |r| {
                if let Some(q) = weak_queued.upgrade() {
                    queued::ClientInner::resolve(&q, r);
                }
                Promise::ok(())
            }));

            // We need to queue up calls in the meantime, so we'll resolve ourselves to a local promise
            // client instead.
            replacement = Box::new(queued_client);

            let _ = message.send();
        }

        for ((), waiter) in self.resolution_waiters.drain() {
            let _ = waiter.send(replacement.clone());
        }

        let old_cap = mem::replace(&mut self.cap, replacement);
        connection_state.add_task(async move {
            drop(old_cap);
            Ok(())
        });

        self.is_resolved = true;
        self.is_broken = is_error;
    }
}

impl<VatId> Drop for PromiseClient<VatId> {
    fn drop(&mut self) {
        let self_ptr = (self) as *const _ as usize;

        if let Some(id) = self.import_id {
            // This object is representing an import promise.  That means the import table may still
            // contain a pointer back to it.  Remove that pointer.  Note that we have to verify that
            // the import still exists and the pointer still points back to this object because this
            // object may actually outlive the import.
            let slots = &mut self.connection_state.imports.borrow_mut().slots;
            if let Some(import) = slots.get_mut(&id) {
                if let Some(c) = &import.app_client {
                    if let Some(cs) = c.upgrade() {
                        if cs.get_ptr() == self_ptr {
                            import.app_client = None;
                        }
                    }
                }
            }
        }

        assert!(
            self.connection_state
                .client_downcast_map
                .borrow_mut()
                .remove(&self_ptr)
                .is_some()
        );
    }
}

impl<VatId> From<Rc<RefCell<PromiseClient<VatId>>>> for Client<VatId> {
    fn from(client: Rc<RefCell<PromiseClient<VatId>>>) -> Self {
        let connection_state = client.borrow().connection_state.clone();
        Self::new(&connection_state, ClientVariant::Promise(client))
    }
}

impl<VatId> Client<VatId> {
    fn reflected(
        state: &Rc<ConnectionState<VatId>>,
        hook: Box<dyn ClientHook>,
    ) -> Box<dyn ClientHook> {
        if hook.get_brand() != state.get_brand() {
            return hook;
        }
        let Some(inner) = Self::from_ptr(hook.get_ptr(), state) else {
            return hook;
        };
        if matches!(inner.variant, ClientVariant::Reflected(_)) {
            return hook;
        }
        Box::new(Self::new(
            state,
            ClientVariant::Reflected(Rc::new(ReflectedClient { inner })),
        ))
    }

    // A promise with outstanding calls resolved to this client. Carry that
    // fact along a promise chain and return whether an embargo is needed now.
    fn promise_resolved_to_this(&self) -> bool {
        match &self.variant {
            ClientVariant::Reflected(client) => {
                client.inner.promise_resolved_to_this();
                true
            }
            ClientVariant::Promise(promise) => {
                // If the resolution points back to the promise being resolved
                // (or forms a cycle), it already has received_call set and is
                // mutably borrowed.
                let Ok(mut promise) = promise.try_borrow_mut() else {
                    return false;
                };
                if promise.is_broken {
                    false
                } else if promise.is_resolved {
                    promise.cap.get_brand() != self.connection_state.get_brand()
                        || Self::from_ptr(promise.cap.get_ptr(), &self.connection_state)
                            .is_some_and(|client| client.promise_resolved_to_this())
                } else {
                    promise.received_call = true;
                    false
                }
            }
            _ => false,
        }
    }

    fn new(connection_state: &Rc<ConnectionState<VatId>>, variant: ClientVariant<VatId>) -> Self {
        let flow_controller = match &variant {
            ClientVariant::Reflected(client) => client.inner.flow_controller.clone(),
            _ => Rc::new(RefCell::new(None)),
        };
        let client = Self {
            connection_state: connection_state.clone(),
            variant,
            flow_controller,
        };
        let weak = client.downgrade();

        // XXX arguably, this should go in each of the variant's constructors.
        connection_state
            .client_downcast_map
            .borrow_mut()
            .insert(client.get_ptr(), weak);
        client
    }
    fn downgrade(&self) -> WeakClient<VatId> {
        let variant = match &self.variant {
            ClientVariant::Reflected(client) => WeakClientVariant::Reflected(Rc::downgrade(client)),
            ClientVariant::Import(import_client) => {
                WeakClientVariant::Import(Rc::downgrade(import_client))
            }
            ClientVariant::Pipeline(pipeline_client) => {
                WeakClientVariant::Pipeline(Rc::downgrade(pipeline_client))
            }
            ClientVariant::Promise(promise_client) => {
                WeakClientVariant::Promise(Rc::downgrade(promise_client))
            }
        };
        WeakClient {
            connection_state: Rc::downgrade(&self.connection_state),
            variant,
            flow_controller: Rc::downgrade(&self.flow_controller),
        }
    }

    fn from_ptr(ptr: usize, connection_state: &ConnectionState<VatId>) -> Option<Self> {
        match connection_state.client_downcast_map.borrow().get(&ptr) {
            Some(c) => c.upgrade(),
            None => None,
        }
    }

    fn write_target(
        &self,
        mut target: crate::rpc_capnp::message_target::Builder,
    ) -> Option<Box<dyn ClientHook>> {
        match &self.variant {
            ClientVariant::Reflected(client) => client.inner.write_target(target),
            ClientVariant::Import(import_client) => {
                target.set_imported_cap(import_client.borrow().import_id);
                None
            }
            ClientVariant::Pipeline(pipeline_client) => {
                let mut builder = target.init_promised_answer();
                let question_ref = &pipeline_client.borrow().question_ref;
                builder.set_question_id(question_ref.borrow().id);
                let mut transform =
                    builder.init_transform(pipeline_client.borrow().ops.len() as u32);
                for idx in 0..pipeline_client.borrow().ops.len() {
                    if let ::capnp::private::capability::PipelineOp::GetPointerField(ordinal) =
                        pipeline_client.borrow().ops[idx]
                    {
                        transform
                            .reborrow()
                            .get(idx as u32)
                            .set_get_pointer_field(ordinal);
                    }
                }
                None
            }
            ClientVariant::Promise(promise_client) => {
                promise_client.borrow_mut().received_call = true;
                self.connection_state
                    .write_target(&*promise_client.borrow().cap, target)
            }
        }
    }

    fn write_descriptor(
        self,
        mut descriptor: cap_descriptor::Builder,
    ) -> capnp::Result<WrittenDescriptor> {
        match &self.variant {
            ClientVariant::Reflected(client) => {
                return client.inner.clone().write_descriptor(descriptor);
            }
            ClientVariant::Import(import_client) => {
                descriptor.set_receiver_hosted(import_client.borrow().import_id);
            }
            ClientVariant::Pipeline(pipeline_client) => {
                let mut promised_answer = descriptor.init_receiver_answer();
                let question_ref = &pipeline_client.borrow().question_ref;
                promised_answer.set_question_id(question_ref.borrow().id);
                let mut transform =
                    promised_answer.init_transform(pipeline_client.borrow().ops.len() as u32);
                for idx in 0..pipeline_client.borrow().ops.len() {
                    if let ::capnp::private::capability::PipelineOp::GetPointerField(ordinal) =
                        pipeline_client.borrow().ops[idx]
                    {
                        transform
                            .reborrow()
                            .get(idx as u32)
                            .set_get_pointer_field(ordinal);
                    }
                }
            }
            ClientVariant::Promise(promise_client) => {
                let cap = {
                    let mut promise = promise_client.borrow_mut();
                    promise.received_call = true;
                    promise.cap.clone()
                };
                return ConnectionState::write_descriptor(&self.connection_state, cap, descriptor);
            }
        }
        Ok(WrittenDescriptor {
            export: None,
            target: Box::new(self),
        })
    }
}

impl<VatId> Clone for Client<VatId> {
    fn clone(&self) -> Self {
        let variant = match &self.variant {
            ClientVariant::Reflected(client) => ClientVariant::Reflected(client.clone()),
            ClientVariant::Import(import_client) => ClientVariant::Import(import_client.clone()),
            ClientVariant::Pipeline(pipeline_client) => {
                ClientVariant::Pipeline(pipeline_client.clone())
            }
            ClientVariant::Promise(promise_client) => {
                ClientVariant::Promise(promise_client.clone())
            }
        };
        Self {
            connection_state: self.connection_state.clone(),
            variant,
            flow_controller: self.flow_controller.clone(),
        }
    }
}

impl<VatId> ClientHook for Client<VatId> {
    fn add_ref(&self) -> Box<dyn ClientHook> {
        Box::new(self.clone())
    }
    fn new_call(
        &self,
        interface_id: u64,
        method_id: u16,
        size_hint: Option<::capnp::MessageSize>,
    ) -> ::capnp::capability::Request<any_pointer::Owned, any_pointer::Owned> {
        let request: Box<dyn RequestHook> =
            match Request::new(self.connection_state.clone(), size_hint, self.clone()) {
                Ok(mut request) => {
                    {
                        let mut call_builder = request.init_call();
                        call_builder.set_interface_id(interface_id);
                        call_builder.set_method_id(method_id);
                    }
                    Box::new(request)
                }
                Err(e) => Box::new(broken::Request::new(e, None)),
            };

        ::capnp::capability::Request::new(request)
    }

    fn call(
        &self,
        interface_id: u64,
        method_id: u16,
        params: Box<dyn ParamsHook>,
        mut results: Box<dyn ResultsHook>,
    ) -> Promise<(), Error> {
        // Implement call() by copying params and results messages.

        let maybe_request = params.get().and_then(|p| {
            let mut request = p
                .target_size()
                .map(|s| self.new_call(interface_id, method_id, Some(s)))?;
            request.get().set_as(p)?;
            Ok(request)
        });

        match maybe_request {
            Err(e) => Promise::err(e),
            Ok(request) => {
                let ::capnp::capability::RemotePromise { promise, .. } = request.send();

                Promise::from_future(async move {
                    let response = promise.await?;
                    results.get()?.set_as(response.get()?)?;
                    Ok(())
                })
            }
        }
        // TODO implement this in terms of direct tail call.
        // We can and should propagate cancellation.
        // (TODO ?)
        // context -> allowCancellation();

        //results.direct_tail_call(request.hook)
    }

    fn get_ptr(&self) -> usize {
        match &self.variant {
            ClientVariant::Reflected(client) => Rc::as_ptr(client) as usize,
            ClientVariant::Import(import_client) => (&*import_client.borrow()) as *const _ as usize,
            ClientVariant::Pipeline(pipeline_client) => {
                (&*pipeline_client.borrow()) as *const _ as usize
            }
            ClientVariant::Promise(promise_client) => promise_client.as_ptr() as usize,
        }
    }

    fn get_brand(&self) -> usize {
        self.connection_state.get_brand()
    }

    fn get_resolved(&self) -> Option<Box<dyn ClientHook>> {
        match &self.variant {
            ClientVariant::Reflected(client) => client.inner.get_resolved(),
            ClientVariant::Import(_import_client) => None,
            ClientVariant::Pipeline(_pipeline_client) => None,
            ClientVariant::Promise(promise_client) => {
                if promise_client.borrow().is_resolved {
                    Some(promise_client.borrow().cap.clone())
                } else {
                    None
                }
            }
        }
    }

    fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, Error>> {
        match &self.variant {
            ClientVariant::Reflected(client) => client.inner.when_more_resolved(),
            ClientVariant::Import(_import_client) => None,
            ClientVariant::Pipeline(_pipeline_client) => None,
            ClientVariant::Promise(promise_client) => {
                let mut promise = promise_client.borrow_mut();
                if promise.is_resolved {
                    Some(Promise::ok(promise.cap.clone()))
                } else {
                    Some(promise.resolution_waiters.push(()))
                }
            }
        }
    }

    fn when_resolved(&self) -> Promise<(), Error> {
        default_when_resolved_impl(self)
    }
}

pub(crate) fn default_when_resolved_impl<C>(client: &C) -> Promise<(), Error>
where
    C: ClientHook,
{
    match client.when_more_resolved() {
        Some(promise) => {
            Promise::from_future(promise.and_then(|resolution| resolution.when_resolved()))
        }
        None => Promise::ok(()),
    }
}

// ===================================

// A set_pipeline() result may still be delivering calls via an earlier promise.
// Keep that path until it reaches the capability the application actually returned,
// then use the exact route described in the Return.
#[derive(Clone)]
struct PostReturnPipeline(Rc<PostReturnPipelineInner>);

struct PostReturnPipelineInner {
    early: Box<dyn PipelineHook>,
    returned: Box<dyn ResultsDoneHook>,
    described: Box<dyn ResultsDoneHook>,
    waiting: RefCell<HashMap<Vec<u16>, Box<dyn ClientHook>>>,
}

impl PostReturnPipeline {
    fn new(
        early: Box<dyn PipelineHook>,
        returned: Box<dyn ResultsDoneHook>,
        described: Box<dyn ResultsDoneHook>,
    ) -> Self {
        Self(Rc::new(PostReturnPipelineInner {
            early,
            returned,
            described,
            waiting: RefCell::new(HashMap::new()),
        }))
    }

    // Follows the links of `current` that have already resolved. Returns whether
    // that leads to `returned`.
    fn reaches(current: &mut Box<dyn ClientHook>, returned: &dyn ClientHook) -> bool {
        loop {
            if current.get_ptr() == returned.get_ptr() {
                return true;
            }
            match current.get_resolved() {
                Some(next) => *current = next,
                None => return false,
            }
        }
    }

    fn mismatch() -> Error {
        Error::failed("set_pipeline() capability differs from returned capability".into())
    }
}

impl PipelineHook for PostReturnPipeline {
    fn add_ref(&self) -> Box<dyn PipelineHook> {
        Box::new(self.clone())
    }

    fn get_pipelined_cap(&self, ops: &[PipelineOp]) -> Box<dyn ClientHook> {
        // Later lookups must join the same queue, even if the early promise has
        // resolved since the first lookup and that queue has yet to drain.
        let key: Vec<u16> = ops
            .iter()
            .filter_map(|op| match op {
                PipelineOp::GetPointerField(index) => Some(*index),
                PipelineOp::Noop => None,
            })
            .collect();
        if let Some(cap) = self.0.waiting.borrow().get(&key) {
            return cap.get_resolved().unwrap_or_else(|| cap.clone());
        }

        let mut early = self.0.early.get_pipelined_cap(ops);
        let get = |results: &dyn ResultsDoneHook| results.get()?.get_pipelined_cap(ops);
        let returned = match get(&*self.0.returned) {
            Ok(cap) => cap,
            Err(e) => return broken::new_cap(e),
        };
        let described = match get(&*self.0.described) {
            Ok(cap) => cap,
            Err(e) => return broken::new_cap(e),
        };
        if Self::reaches(&mut early, &*returned) {
            return described;
        }
        let Some(mut wait) = early.when_more_resolved() else {
            return broken::new_cap(Self::mismatch());
        };
        let cap: Box<dyn ClientHook> = crate::new_future_client(async move {
            // `wait` does not keep its capability alive. Once `Finish` arrives, nothing
            // else might be holding that capability, so hold it here until it resolves.
            let mut _waiting_on = early;
            loop {
                let mut current = wait.await?;
                if Self::reaches(&mut current, &*returned) {
                    return Ok(described);
                }
                wait = current.when_more_resolved().ok_or_else(Self::mismatch)?;
                _waiting_on = current;
            }
        });
        self.0.waiting.borrow_mut().insert(key, cap.clone());
        cap
    }
}

struct SingleCapPipeline {
    cap: Box<dyn ClientHook>,
}

impl SingleCapPipeline {
    fn new(cap: Box<dyn ClientHook>) -> Self {
        Self { cap }
    }
}

impl PipelineHook for SingleCapPipeline {
    fn add_ref(&self) -> Box<dyn PipelineHook> {
        Box::new(Self {
            cap: self.cap.clone(),
        })
    }
    fn get_pipelined_cap(&self, ops: &[PipelineOp]) -> Box<dyn ClientHook> {
        if ops.is_empty() {
            self.cap.add_ref()
        } else {
            broken::new_cap(Error::failed("Invalid pipeline transform.".to_string()))
        }
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    struct IdleConnection;
    impl crate::Connection<()> for IdleConnection {
        fn get_peer_vat_id(&self) {}
        fn new_outgoing_message(&mut self, _: u32) -> Box<dyn crate::OutgoingMessage> {
            panic!("no RPC messages expected")
        }
        fn receive_incoming_message(
            &mut self,
        ) -> Promise<Option<Box<dyn crate::IncomingMessage>>, Error> {
            Promise::from_future(future::pending())
        }
        fn shutdown(&mut self, _: capnp::Result<()>) -> Promise<(), Error> {
            Promise::ok(())
        }
    }

    fn ready_work_after_owner_drop(cancel: bool, poll_before_cancel: bool) {
        let (disconnect, _disconnected) = oneshot::channel();
        let (tasks, state) = ConnectionState::new(
            broken::new_cap(Error::failed("unused bootstrap".into())),
            Box::new(IdleConnection),
            disconnect,
        );
        let ran = Rc::new(Cell::new(false));
        let task_ran = ran.clone();
        let (ready, receive_ready) = oneshot::channel::<()>();
        let owner = state.eagerly_evaluate(Promise::from_future(async move {
            receive_ready.await.map_err(crate::canceled_to_error)?;
            task_ran.set(true);
            Ok(())
        }));
        let mut tasks = Box::pin(tasks);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        if poll_before_cancel {
            assert!(tasks.as_mut().poll(&mut cx).is_pending());
        }
        let mut owner = Some(owner);
        if cancel {
            drop(owner.take());
        }
        // Make both the computation and cancellation ready before the next poll.
        // Model owner cancellation racing a ready resolution, without timing.
        ready.send(()).unwrap();
        assert!(tasks.as_mut().poll(&mut cx).is_pending());
        assert_eq!(ran.get(), !cancel);
        drop(owner);
    }

    #[test]
    fn canceled_ready_work_is_not_polled() {
        ready_work_after_owner_drop(true, false);
        ready_work_after_owner_drop(true, true);
    }

    #[test]
    fn owned_ready_work_is_polled() {
        ready_work_after_owner_drop(false, false);
        ready_work_after_owner_drop(false, true);
    }
}

#[cfg(test)]
mod disconnect_tests {
    use super::*;
    use crate::VatNetwork;
    use crate::rpc_twoparty_capnp::Side;

    fn new_connection_state() -> (TaskSet<Error>, Rc<ConnectionState<Side>>) {
        let mut network = crate::twoparty::VatNetwork::new(
            futures::io::Cursor::new(Vec::<u8>::new()),
            futures::io::Cursor::new(Vec::<u8>::new()),
            Side::Client,
            Default::default(),
        );
        let (disconnect, _disconnected) = oneshot::channel();
        ConnectionState::new(
            broken::new_cap(Error::failed("unused bootstrap".into())),
            network.connect(Side::Server).unwrap(),
            disconnect,
        )
    }

    fn assert_disconnected_with(error: Error, extra: &str) {
        assert_eq!(error.kind, capnp::ErrorKind::Disconnected);
        assert_eq!(error.extra(), extra);
    }

    struct DropAction(Box<dyn Fn()>);
    impl Drop for DropAction {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    #[derive(Clone)]
    struct Server(Rc<DropAction>);
    impl capnp::capability::Server for Server {
        fn dispatch_call(
            self,
            _: u64,
            _: u16,
            _: capnp::capability::Params<any_pointer::Owned>,
            _: capnp::capability::Results<any_pointer::Owned>,
        ) -> capnp::capability::DispatchCallResult {
            unimplemented!()
        }
        fn as_ptr(&self) -> usize {
            Rc::as_ptr(&self.0) as usize
        }
    }

    fn export_on_drop(state: &ConnectionState<Side>, action: impl Fn() + 'static) {
        let server = Server(Rc::new(DropAction(Box::new(action))));
        let hook: Box<dyn ClientHook> = Box::new(local::Client::new(server));
        let ptr = hook.get_ptr();
        let export_id = state.exports.borrow_mut().push(Export::new(hook));
        state.exports_by_cap.borrow_mut().insert(ptr, export_id);
    }

    #[test]
    fn reentrant_disconnect_from_export_drop() {
        let (_tasks, state) = new_connection_state();
        let weak = Rc::downgrade(&state);
        export_on_drop(&state, move || {
            let state = weak.upgrade().unwrap();
            assert!(state.new_outgoing_message(0).is_err());
            state.disconnect(Error::disconnected("reentrant".into()));
        });

        state.disconnect(Error::disconnected("first".into()));

        let error = state.connection.borrow().as_ref().err().unwrap().clone();
        assert_disconnected_with(error, "first");
        assert!(state.exports_by_cap.borrow().is_empty());
    }

    #[cfg(panic = "unwind")]
    fn check_destructor_panic(multiple: bool) {
        struct FirstPanic(&'static str);

        let (_tasks, state) = new_connection_state();
        let (tx, mut completion) = oneshot::channel();
        state.disconnect_fulfiller.replace(Some(tx));

        export_on_drop(&state, || {
            std::panic::panic_any(FirstPanic("first destructor"))
        });
        let secondary_payload_drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        if multiple {
            struct PanickingPayload(std::sync::Arc<std::sync::atomic::AtomicUsize>);
            impl Drop for PanickingPayload {
                fn drop(&mut self) {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    panic!("secondary payload destructor");
                }
            }
            let payload_drops = secondary_payload_drops.clone();
            export_on_drop(&state, move || {
                std::panic::panic_any(PanickingPayload(payload_drops.clone()))
            });
        }
        let drops = Rc::new(Cell::new(0));
        let observed = drops.clone();
        export_on_drop(&state, move || observed.set(observed.get() + 1));

        let resolve_drops = Rc::new(Cell::new(0));
        if multiple {
            for index in 0..2 {
                let observed = resolve_drops.clone();
                let on_drop = DropAction(Box::new(move || {
                    observed.set(observed.get() + 1);
                    assert_ne!(index, 0, "resolve destructor");
                }));
                let mut export = Export::new(broken::new_cap(Error::failed("unused".into())));
                export.resolve_op = Promise::from_future(async move {
                    let _on_drop = on_drop;
                    future::pending::<Result<(), Error>>().await
                });
                state.exports.borrow_mut().push(export);
            }
        }

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.disconnect(Error::disconnected("first".into()));
        }))
        .unwrap_err();
        assert_eq!(
            panic.downcast_ref::<FirstPanic>().map(|panic| panic.0),
            Some("first destructor")
        );
        assert_eq!(drops.get(), 1);
        assert_eq!(resolve_drops.get(), usize::from(multiple) * 2);
        assert_eq!(
            secondary_payload_drops.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(multiple)
        );
        state.disconnect(Error::disconnected("repeated".into()));
        assert_eq!(drops.get(), 1);
        let error = state.connection.borrow().as_ref().err().unwrap().clone();
        assert_disconnected_with(error, "first");
        let notified = completion.try_recv().unwrap().is_some();
        let cached = state.disconnect_promise.borrow().is_some();
        assert!(notified && cached, "notified={notified}, cached={cached}");
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn destructor_panic_does_not_skip_exports_or_disconnect_completion() {
        check_destructor_panic(false);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn multiple_destructor_panics_preserve_first_cause() {
        // A second panic during unwinding aborts the process. Keep the harness alive.
        const CHILD: &str = "CAPNP_RPC_DISCONNECT_PANIC_CHILD";
        if std::env::var_os(CHILD).is_some() {
            check_destructor_panic(true);
            eprintln!("disconnect checks passed");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rpc::disconnect_tests::multiple_destructor_panics_preserve_first_cause",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stderr.contains("disconnect checks passed"),
            "child exited with {}: {stderr}",
            output.status
        );
    }

    #[test]
    fn request_built_before_disconnect_fails_on_send() {
        let (_tasks, state) = new_connection_state();
        let target = ConnectionState::import(&state, 7, false);
        let request = target.new_call(0, 0, None);
        let streaming_request = target.new_call(0, 0, None);

        state.disconnect(Error::disconnected("gone".into()));

        let Some(Err(error)) = request.send().promise.now_or_never() else {
            panic!("expected immediate error");
        };
        assert_disconnected_with(error, "gone");
        let Some(Err(error)) = streaming_request.hook.send_streaming().now_or_never() else {
            panic!("expected immediate error");
        };
        assert_disconnected_with(error, "gone");
        assert_eq!(state.questions.borrow().iter().count(), 0);
    }

    #[test]
    fn bootstrap_after_disconnect_is_broken() {
        let (_tasks, state) = new_connection_state();
        state.disconnect(Error::disconnected("gone".into()));
        let cap = ConnectionState::bootstrap(&state);
        let Some(Err(error)) = cap.new_call(0, 0, None).send().promise.now_or_never() else {
            panic!("expected broken capability");
        };
        assert_disconnected_with(error, "gone");
        assert_eq!(state.questions.borrow().iter().count(), 0);
    }

    #[test]
    fn message_loop_ends_when_peer_closes_after_state_is_dropped() {
        let (mut tasks, state) = new_connection_state();
        state.disconnect(Error::disconnected("local disconnect".into()));
        drop(state);

        // The pending receive now reads end of stream with no connection state left.
        assert!((&mut tasks).now_or_never().is_none());
    }

    /// The `ClientHook` callback that `DisconnectingHook` disconnects from.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum DisconnectAt {
        /// Dropping the hook (e.g. the temporary clone that `write_descriptors()` makes).
        Drop,
        GetPtr,
        /// `add_ref()`, which `write_descriptor()` calls when it creates a new export.
        AddRef,
        WhenMoreResolved,
    }

    /// Wraps a capability and disconnects the connection the first time the RPC system
    /// calls `disconnect_at` while serializing it.
    ///
    /// Only clones made by `add_ref()` are armed, so the hook that the test constructs
    /// (and any calls the test makes on it directly) never trigger the disconnect.
    struct DisconnectingHook {
        inner: Box<dyn ClientHook>,
        connection: Weak<ConnectionState<Side>>,
        /// Set once the disconnect has happened. Tests also hold a `Weak` to it to check
        /// that every clone of the hook was released.
        observed: Rc<Cell<bool>>,
        armed: bool,
        disconnect_at: DisconnectAt,
    }

    impl DisconnectingHook {
        fn new(
            state: &Rc<ConnectionState<Side>>,
            inner: Box<dyn ClientHook>,
            disconnect_at: DisconnectAt,
        ) -> Self {
            Self {
                inner,
                connection: Rc::downgrade(state),
                observed: Rc::new(Cell::new(false)),
                armed: false,
                disconnect_at,
            }
        }

        fn maybe_disconnect(&self, at: DisconnectAt) {
            if self.armed && self.disconnect_at == at && !self.observed.replace(true) {
                if let Some(state) = self.connection.upgrade() {
                    state.disconnect(Error::disconnected(DURING_SERIALIZATION.into()));
                }
            }
        }
    }

    impl Drop for DisconnectingHook {
        fn drop(&mut self) {
            self.maybe_disconnect(DisconnectAt::Drop);
        }
    }

    impl ClientHook for DisconnectingHook {
        fn add_ref(&self) -> Box<dyn ClientHook> {
            self.maybe_disconnect(DisconnectAt::AddRef);
            Box::new(Self {
                inner: self.inner.clone(),
                connection: self.connection.clone(),
                observed: self.observed.clone(),
                armed: true,
                disconnect_at: self.disconnect_at,
            })
        }

        fn new_call(
            &self,
            interface: u64,
            method: u16,
            hint: Option<capnp::MessageSize>,
        ) -> capnp::capability::Request<any_pointer::Owned, any_pointer::Owned> {
            self.inner.new_call(interface, method, hint)
        }

        fn call(
            &self,
            interface: u64,
            method: u16,
            params: Box<dyn ParamsHook>,
            results: Box<dyn ResultsHook>,
        ) -> Promise<(), Error> {
            self.inner.call(interface, method, params, results)
        }

        fn get_brand(&self) -> usize {
            self.inner.get_brand()
        }

        fn get_ptr(&self) -> usize {
            self.maybe_disconnect(DisconnectAt::GetPtr);
            self.inner.get_ptr()
        }

        fn get_resolved(&self) -> Option<Box<dyn ClientHook>> {
            None
        }

        fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, Error>> {
            self.maybe_disconnect(DisconnectAt::WhenMoreResolved);
            self.inner.when_more_resolved()
        }

        fn when_resolved(&self) -> Promise<(), Error> {
            default_when_resolved_impl(self)
        }
    }

    const DURING_SERIALIZATION: &str = "closed during serialization";

    fn expect_serialization_disconnect<T>(completion: Option<Result<T, Error>>) {
        let Some(Err(error)) = completion else {
            panic!("expected immediate error");
        };
        assert_disconnected_with(error, DURING_SERIALIZATION);
    }

    /// Checks that nothing was left in the connection's tables and that every clone of
    /// the capability was released.
    fn assert_cleaned_up(state: &ConnectionState<Side>, observed: Rc<Cell<bool>>) {
        assert!(
            observed.get(),
            "the disconnecting callback was not exercised"
        );
        assert_eq!(state.questions.borrow().iter().count(), 0);
        assert_eq!(state.exports.borrow().iter().count(), 0);
        assert!(state.exports_by_cap.borrow().is_empty());
        let witness = Rc::downgrade(&observed);
        drop(observed);
        assert!(witness.upgrade().is_none(), "the capability was retained");
    }

    #[derive(Clone, Copy, Debug)]
    enum SendKind {
        Ordinary,
        Streaming,
        StreamingWithController,
        Tail,
    }

    struct UnusedFlowController;

    impl crate::FlowController for UnusedFlowController {
        fn send(
            &mut self,
            _: Box<dyn crate::OutgoingMessage>,
            _: Promise<(), Error>,
        ) -> Promise<(), Error> {
            panic!("a disconnected request reached the flow controller");
        }

        fn wait_all_acked(&mut self) -> Promise<(), Error> {
            Promise::ok(())
        }
    }

    /// Sends a request whose params carry a `DisconnectingHook`, for each kind of send,
    /// and checks that the request fails without creating a question or leaking exports.
    fn check_disconnect_while_writing_params(disconnect_at: DisconnectAt) {
        for kind in [
            SendKind::Ordinary,
            SendKind::Streaming,
            SendKind::StreamingWithController,
            SendKind::Tail,
        ] {
            let (_tasks, state) = new_connection_state();
            let target = ConnectionState::import(&state, 17, false);
            if matches!(kind, SendKind::StreamingWithController) {
                let client = Client::from_ptr(target.get_ptr(), &state).unwrap();
                *client.flow_controller.borrow_mut() = Some(Box::new(UnusedFlowController));
            }
            let inner = if disconnect_at == DisconnectAt::Drop {
                ConnectionState::import(&state, 23, false)
            } else {
                broken::new_cap(Error::failed("unused local cap".into()))
            };
            let cap = DisconnectingHook::new(&state, inner, disconnect_at);
            let observed = cap.observed.clone();
            if disconnect_at == DisconnectAt::GetPtr {
                // The disconnect must clear a previously exported capability,
                // without the resumed descriptor path recreating its export.
                let ptr = cap.get_ptr();
                let export_id = state.exports.borrow_mut().push(Export::new(cap.add_ref()));
                state.exports_by_cap.borrow_mut().insert(ptr, export_id);
            }
            let mut request = target.new_call(0, 0, None);
            let mut params = request
                .get()
                .initn_as::<capnp::any_pointer_list::Builder>(2);
            params.reborrow().get(0).set_as_capability(Box::new(cap));
            // A later descriptor must not create an export after the first
            // descriptor's callback has completed disconnect cleanup.
            params
                .get(1)
                .set_as_capability(broken::new_cap(Error::failed("later cap".into())));
            assert!(state.connection.borrow().is_ok());
            match kind {
                SendKind::Ordinary => {
                    let result = request.send();
                    assert_eq!(state.questions.borrow().iter().count(), 0, "{kind:?}");
                    expect_serialization_disconnect(result.promise.now_or_never());
                    let pipelined = result.pipeline.as_cap().new_call(0, 0, None).send();
                    expect_serialization_disconnect(pipelined.promise.now_or_never());
                }
                SendKind::Streaming | SendKind::StreamingWithController => {
                    let result = request.hook.send_streaming();
                    assert_eq!(state.questions.borrow().iter().count(), 0, "{kind:?}");
                    expect_serialization_disconnect(result.now_or_never());
                }
                SendKind::Tail => assert!(request.hook.tail_send().is_none()),
            }
            assert_cleaned_up(&state, observed);
        }
    }

    #[test]
    fn disconnect_while_writing_params_on_drop() {
        check_disconnect_while_writing_params(DisconnectAt::Drop);
    }

    #[test]
    fn disconnect_after_last_param_descriptor() {
        // Unlike check_disconnect_while_writing_params(), there is no later descriptor
        // whose checks could notice the disconnect, so this exercises the final check in
        // write_descriptors().
        let (_tasks, state) = new_connection_state();
        let target = ConnectionState::import(&state, 17, false);
        let cap = DisconnectingHook::new(
            &state,
            ConnectionState::import(&state, 23, false),
            DisconnectAt::Drop,
        );
        let observed = cap.observed.clone();
        let mut request = target.new_call(0, 0, None);
        request.get().set_as_capability(Box::new(cap));

        let result = request.send();

        assert_eq!(state.questions.borrow().iter().count(), 0);
        expect_serialization_disconnect(result.promise.now_or_never());
        assert_cleaned_up(&state, observed);
    }

    #[test]
    fn disconnect_while_writing_params_on_get_ptr() {
        check_disconnect_while_writing_params(DisconnectAt::GetPtr);
    }

    #[test]
    fn disconnect_while_writing_params_on_add_ref() {
        check_disconnect_while_writing_params(DisconnectAt::AddRef);
    }

    #[test]
    fn disconnect_while_writing_params_on_when_more_resolved() {
        check_disconnect_while_writing_params(DisconnectAt::WhenMoreResolved);
    }

    #[test]
    fn disconnect_while_writing_promise_descriptor() {
        let (_tasks, state) = new_connection_state();
        let target = ConnectionState::import(&state, 17, false);
        let cap = DisconnectingHook::new(
            &state,
            broken::new_cap(Error::failed("unused local cap".into())),
            DisconnectAt::GetPtr,
        );
        let observed = cap.observed.clone();
        // An unresolved promise uses Client::write_descriptor() recursively.
        // It is not an imported promise, so disconnect does not resolve it.
        let promise = Client::from(PromiseClient::new(&state, Box::new(cap), None));
        let mut request = target.new_call(0, 0, None);
        request.get().set_as_capability(Box::new(promise));

        let result = request.send();

        assert_eq!(state.questions.borrow().iter().count(), 0);
        expect_serialization_disconnect(result.promise.now_or_never());
        assert_cleaned_up(&state, observed);
    }

    #[test]
    fn disconnect_while_writing_results() {
        let (_tasks, state) = new_connection_state();
        let cap = DisconnectingHook::new(
            &state,
            ConnectionState::import(&state, 23, false),
            DisconnectAt::Drop,
        );
        let observed = cap.observed.clone();
        let context = CallContext::new(&state, 0, false);
        let mut answer = Answer::new();
        answer.call_context = Some(Rc::downgrade(&context));
        let (done, completion) = oneshot::channel();
        let (pipeline_sender, _pipeline) = queued::Pipeline::new();
        let mut results = Results::new(context, done, Some(pipeline_sender.weak_clone()));
        state.answers.borrow_mut().slots.insert(0, answer);
        results.get().unwrap().set_as_capability(Box::new(cap));
        drop(results);
        let inner = completion.now_or_never().unwrap().unwrap();

        expect_serialization_disconnect(Some(ResultsDone::from_results_inner(
            Ok(inner),
            Ok(()),
            pipeline_sender,
        )));

        {
            let answers = state.answers.borrow();
            let answer = answers.slots.get(&0).unwrap();
            assert!(answer.call_context.is_none());
            assert!(answer.result_exports.is_empty());
        }
        assert_cleaned_up(&state, observed);
    }

    #[test]
    fn embargo_reflected_resolutions() {
        let (_tasks, state) = new_connection_state();
        let destination = ConnectionState::import(&state, 23, false);
        let export = state
            .exports
            .borrow_mut()
            .push(Export::new(destination.clone()));
        let mut answer = Answer::new();
        answer.pipeline = Some(Box::new(SingleCapPipeline::new(destination.clone())));
        state.answers.borrow_mut().slots.insert(5, answer);

        // Both reflected descriptors and the direct descriptor identify the
        // exact same import. Only the peer's route to that import differs.
        let mut descriptors = capnp::message::Builder::new_default();
        let mut table = descriptors
            .init_root::<payload::Builder>()
            .init_cap_table(3);
        table.reborrow().get(0).set_receiver_hosted(export);
        table
            .reborrow()
            .get(1)
            .init_receiver_answer()
            .set_question_id(5);
        table.get(2).set_sender_hosted(23);
        let table = descriptors
            .get_root_as_reader::<payload::Reader>()
            .unwrap()
            .get_cap_table()
            .unwrap();
        for (index, descriptor) in table.iter().enumerate() {
            let promise_id = index as u32 + 10;
            let promise = ConnectionState::import(&state, promise_id, true);
            let _early = promise.new_call(0, 0, None).send();

            // Carry the early call through a second promise without issuing
            // another call between the two Resolve messages.
            let mut msg = capnp::message::Builder::new_default();
            let mut resolve = msg.init_root::<resolve::Builder>();
            resolve.set_promise_id(promise_id);
            let second_id = promise_id + 3;
            resolve.init_cap().set_sender_promise(second_id);
            ConnectionState::handle_resolve(&state, msg.get_root_as_reader().unwrap()).unwrap();
            assert_eq!(state.embargoes.borrow().iter().count(), 0);

            let mut resolve = msg.init_root::<resolve::Builder>();
            resolve.set_promise_id(second_id);
            resolve.set_cap(descriptor).unwrap();
            ConnectionState::handle_resolve(&state, msg.get_root_as_reader().unwrap()).unwrap();
            let mut ready = promise.when_resolved();
            if !matches!(descriptor.which().unwrap(), cap_descriptor::SenderHosted(_)) {
                assert_eq!(state.embargoes.borrow().iter().count(), 1);
                assert!((&mut ready).now_or_never().is_none());
                let mut reply = msg.init_root::<disembargo::Builder>();
                let mut target = reply.reborrow().init_target();
                match descriptor.which().unwrap() {
                    cap_descriptor::ReceiverHosted(id) => target.set_imported_cap(id),
                    cap_descriptor::ReceiverAnswer(answer) => {
                        target.set_promised_answer(answer.unwrap()).unwrap()
                    }
                    _ => unreachable!(),
                }
                reply.init_context().set_receiver_loopback(0);
                ConnectionState::handle_disembargo(&state, msg.get_root_as_reader().unwrap())
                    .unwrap();
            }
            assert_eq!(state.embargoes.borrow().iter().count(), 0);
            assert!(ready.now_or_never().unwrap().is_ok());
            let target = promise;
            let wire = msg.init_root::<cap_descriptor::Builder>();
            assert!(
                ConnectionState::write_descriptor(&state, target, wire)
                    .unwrap()
                    .export
                    .is_none()
            );
            assert!(matches!(
                msg.get_root_as_reader::<cap_descriptor::Reader>()
                    .unwrap()
                    .which(),
                Ok(cap_descriptor::ReceiverHosted(23))
            ));
        }
        state.disconnect(Error::disconnected("test complete".into()));
    }

    #[test]
    fn embargo_already_resolved_chained_promises() {
        let (_tasks, state) = new_connection_state();
        let destination = ConnectionState::import(&state, 23, false);
        let export = state.exports.borrow_mut().push(Export::new(destination));

        // Keep an early answer pipeline pointing to the middle promise. The peer
        // can legally reference this answer even after resolving the promise.
        let head = ConnectionState::import(&state, 20, true);
        let middle = ConnectionState::import(&state, 21, true);
        let mut answer = Answer::new();
        answer.pipeline = Some(Box::new(SingleCapPipeline::new(middle)));
        state.answers.borrow_mut().slots.insert(5, answer);
        let _early_call = head.new_call(0, 0, None).send();

        let mut msg = capnp::message::Builder::new_default();
        let mut resolve = msg.init_root::<resolve::Builder>();
        resolve.set_promise_id(21);
        resolve.init_cap().set_sender_promise(22);
        ConnectionState::handle_resolve(&state, msg.get_root_as_reader().unwrap()).unwrap();

        let mut resolve = msg.init_root::<resolve::Builder>();
        resolve.set_promise_id(20);
        resolve.init_cap().init_receiver_answer().set_question_id(5);
        ConnectionState::handle_resolve(&state, msg.get_root_as_reader().unwrap()).unwrap();
        assert_eq!(state.embargoes.borrow().iter().count(), 1);

        let mut ready = head.when_resolved();
        assert!((&mut ready).now_or_never().is_none());
        let mut reply = msg.init_root::<disembargo::Builder>();
        reply
            .reborrow()
            .init_target()
            .init_promised_answer()
            .set_question_id(5);
        reply.init_context().set_receiver_loopback(0);
        ConnectionState::handle_disembargo(&state, msg.get_root_as_reader().unwrap()).unwrap();
        assert_eq!(state.embargoes.borrow().iter().count(), 0);
        assert!((&mut ready).now_or_never().is_none());

        // The outstanding call must have propagated through the already-resolved
        // middle promise. Reflecting the tail now requires a second loopback.
        let mut resolve = msg.init_root::<resolve::Builder>();
        resolve.set_promise_id(22);
        resolve.init_cap().set_receiver_hosted(export);
        ConnectionState::handle_resolve(&state, msg.get_root_as_reader().unwrap()).unwrap();
        assert_eq!(state.embargoes.borrow().iter().count(), 1);
        assert!((&mut ready).now_or_never().is_none());

        let mut reply = msg.init_root::<disembargo::Builder>();
        reply.reborrow().init_target().set_imported_cap(export);
        reply.init_context().set_receiver_loopback(0);
        ConnectionState::handle_disembargo(&state, msg.get_root_as_reader().unwrap()).unwrap();
        assert_eq!(state.embargoes.borrow().iter().count(), 0);
        assert!(ready.now_or_never().unwrap().is_ok());
        state.disconnect(Error::disconnected("test complete".into()));
    }

    #[test]
    fn no_embargo_when_resolving_to_a_rejected_promise() {
        let (_tasks, state) = new_connection_state();
        let head = ConnectionState::import(&state, 20, true);
        let _rejected = ConnectionState::import(&state, 21, true);
        let _early_call = head.new_call(0, 0, None).send();

        let mut msg = capnp::message::Builder::new_default();
        let mut resolve = msg.init_root::<resolve::Builder>();
        resolve.set_promise_id(21);
        resolve.init_exception().set_reason("rejected");
        ConnectionState::handle_resolve(&state, msg.get_root_as_reader().unwrap()).unwrap();

        // The peer has nothing that points back to us, so it could not answer a loopback.
        let mut resolve = msg.init_root::<resolve::Builder>();
        resolve.set_promise_id(20);
        resolve.init_cap().set_sender_hosted(21);
        ConnectionState::handle_resolve(&state, msg.get_root_as_reader().unwrap()).unwrap();
        assert_eq!(state.embargoes.borrow().iter().count(), 0);
        assert!(head.when_resolved().now_or_never().is_some());
        state.disconnect(Error::disconnected("test complete".into()));
    }

    fn single_cap_result(cap: Box<dyn ClientHook>) -> Box<dyn ResultsDoneHook> {
        use capnp::traits::ImbueMut;
        let mut message = capnp::message::Builder::new_default();
        let mut caps = Vec::new();
        let mut root = message.init_root::<any_pointer::Builder>();
        root.imbue_mut(&mut caps);
        root.set_as_capability(cap);
        Box::new(local::ResultsDone::new(message, caps))
    }

    #[test]
    fn published_pipeline_uses_the_route_written_at_return() {
        let (_tasks, state) = new_connection_state();
        let early = queued::Client::new(None);
        let returned = ConnectionState::import(&state, 23, true);
        let mut msg = capnp::message::Builder::new_default();
        let described = ConnectionState::write_descriptor(
            &state,
            returned.clone(),
            msg.init_root::<cap_descriptor::Builder>(),
        )
        .unwrap();
        assert!(matches!(
            msg.get_root_as_reader::<cap_descriptor::Reader>()
                .unwrap()
                .which()
                .unwrap(),
            cap_descriptor::ReceiverHosted(23)
        ));

        // The imported promise changes destination after serialization but before
        // the application's separately published pipeline catches up to it.
        let mut resolve = msg.init_root::<resolve::Builder>();
        resolve.set_promise_id(23);
        resolve.init_cap().set_sender_hosted(42);
        ConnectionState::handle_resolve(&state, msg.get_root_as_reader().unwrap()).unwrap();
        let pipeline = PostReturnPipeline::new(
            Box::new(SingleCapPipeline::new(early.add_ref())),
            single_cap_result(returned.clone()),
            single_cap_result(described.target),
        );
        let first = pipeline.get_pipelined_cap(&[]);
        let mut ready = first.when_resolved();
        assert!((&mut ready).now_or_never().is_none());
        queued::ClientInner::resolve(&early.inner, Ok(returned));
        let second = pipeline.get_pipelined_cap(&[]);
        assert_eq!(first.get_ptr(), second.get_ptr());
        assert!(ready.now_or_never().unwrap().is_ok());
        ConnectionState::write_descriptor(
            &state,
            second,
            msg.init_root::<cap_descriptor::Builder>(),
        )
        .unwrap();
        assert!(matches!(
            msg.get_root_as_reader::<cap_descriptor::Reader>()
                .unwrap()
                .which()
                .unwrap(),
            cap_descriptor::ReceiverHosted(23)
        ));
        state.disconnect(Error::disconnected("test complete".into()));
    }

    #[test]
    fn published_pipeline_rejects_mismatch() {
        let (_tasks, state) = new_connection_state();

        // A settled mismatch must fail rather than route to the early capability.
        let cap_a = broken::new_cap(Error::failed("cap_a".into()));
        let cap_b = broken::new_cap(Error::failed("cap_b".into()));
        let mismatch = PostReturnPipeline::new(
            Box::new(SingleCapPipeline::new(cap_a)),
            single_cap_result(cap_b.clone()),
            single_cap_result(cap_b),
        );
        let err = mismatch
            .get_pipelined_cap(&[])
            .new_call(0, 0, None)
            .send()
            .promise
            .now_or_never()
            .unwrap()
            .err()
            .unwrap();
        assert_eq!(
            err.extra(),
            "set_pipeline() capability differs from returned capability"
        );

        state.disconnect(Error::disconnected("test complete".into()));
    }

    #[test]
    fn connected_descriptors_preserve_capability_identity() {
        let (_tasks, state) = new_connection_state();
        let cap = broken::new_cap(Error::failed("unused local cap".into()));
        let ptr = cap.get_ptr();
        let imported = ConnectionState::import(&state, 23, false);
        let caps = [Some(cap.clone()), Some(cap), Some(imported)];
        let mut message = capnp::message::Builder::new_default();
        let payload = message.init_root::<payload::Builder>();
        let exports = ConnectionState::write_descriptors(&state, &caps, payload, drop).unwrap();
        assert_eq!(exports.len(), 2);
        assert_eq!(exports[0], exports[1]);
        assert_eq!(state.exports_by_cap.borrow()[&ptr], exports[0]);
        assert_eq!(state.exports.borrow().iter().count(), 1);
        assert_eq!(
            state
                .exports
                .borrow_mut()
                .find(exports[0])
                .unwrap()
                .refcount,
            2
        );
        let descriptors = message
            .get_root_as_reader::<payload::Reader>()
            .unwrap()
            .get_cap_table()
            .unwrap();
        assert!(matches!(
            descriptors.get(2).which().unwrap(),
            cap_descriptor::ReceiverHosted(23)
        ));
        state.disconnect(Error::disconnected("test complete".into()));
    }

    #[test]
    fn exception_details_wire_encoding() {
        // An error without details must leave the `details` pointer null on the wire.
        let plain = Error::failed("plain failure".into());
        let mut message = capnp::message::Builder::new_default();
        from_error(&plain, message.init_root::<exception::Builder>());
        let reader = message.get_root_as_reader::<exception::Reader>().unwrap();
        assert!(!reader.has_details());
        let decoded = remote_exception_to_error(reader);
        assert_eq!(decoded.kind, capnp::ErrorKind::Failed);
        assert_eq!(decoded.extra(), "remote exception: plain failure");
        assert!(decoded.get_details().is_empty());

        // Details preserve `ErrorKind` across all four RPC exception types, including empty data.
        for kind in [
            capnp::ErrorKind::Failed,
            capnp::ErrorKind::Overloaded,
            capnp::ErrorKind::Disconnected,
            capnp::ErrorKind::Unimplemented,
        ] {
            let mut err = Error::new(kind, "detailed".into());
            err.set_detail(10, b"alpha".to_vec());
            err.set_detail(20, vec![]);
            let mut msg = capnp::message::Builder::new_default();
            from_error(&err, msg.init_root::<exception::Builder>());
            let reader = msg.get_root_as_reader::<exception::Reader>().unwrap();
            assert!(reader.has_details());
            let decoded = remote_exception_to_error(reader);
            assert_eq!(decoded.kind, kind);
            assert_eq!(decoded.extra(), "remote exception: detailed");
            assert_eq!(decoded.get_detail(10), Some(&b"alpha"[..]));
            assert_eq!(decoded.get_detail(20), Some(&b""[..]));
            assert_eq!(decoded.get_detail(30), None);
        }

        // A detail entry whose `data` pointer is null is ignored (matching capnproto-c++).
        let mut msg = capnp::message::Builder::new_default();
        {
            let mut exc = msg.init_root::<exception::Builder>();
            exc.set_type(exception::Type::Failed);
            exc.set_reason("null detail data");
            let mut details = exc.init_details(2);
            details.reborrow().get(0).set_detail_id(1);
            let mut second = details.get(1);
            second.set_detail_id(2);
            second.set_data(b"present");
        }
        let decoded =
            remote_exception_to_error(msg.get_root_as_reader::<exception::Reader>().unwrap());
        assert_eq!(decoded.get_detail(1), None);
        assert_eq!(decoded.get_detail(2), Some(&b"present"[..]));
    }
}

#[cfg(test)]
mod request_size_tests {
    use super::*;
    use crate::VatNetwork;
    use crate::rpc_twoparty_capnp::Side;

    /// What the RPC system asked the connection for, per outgoing message.
    #[derive(Default)]
    struct Recorded {
        first_segment_words: Vec<u32>,
        sent_segment_counts: Vec<usize>,
    }

    struct RecordingConnection {
        inner: Box<dyn crate::Connection<Side>>,
        recorded: Rc<RefCell<Recorded>>,
    }

    impl crate::Connection<Side> for RecordingConnection {
        fn get_peer_vat_id(&self) -> Side {
            self.inner.get_peer_vat_id()
        }
        fn new_outgoing_message(&mut self, words: u32) -> Box<dyn crate::OutgoingMessage> {
            self.recorded.borrow_mut().first_segment_words.push(words);
            Box::new(RecordingMessage {
                inner: self.inner.new_outgoing_message(words),
                recorded: self.recorded.clone(),
            })
        }
        fn receive_incoming_message(
            &mut self,
        ) -> Promise<Option<Box<dyn crate::IncomingMessage>>, Error> {
            Promise::from_future(future::pending())
        }
        fn shutdown(&mut self, result: capnp::Result<()>) -> Promise<(), Error> {
            self.inner.shutdown(result)
        }
    }

    struct RecordingMessage {
        inner: Box<dyn crate::OutgoingMessage>,
        recorded: Rc<RefCell<Recorded>>,
    }

    impl crate::OutgoingMessage for RecordingMessage {
        fn get_body(&mut self) -> capnp::Result<any_pointer::Builder<'_>> {
            self.inner.get_body()
        }
        fn get_body_as_reader(&self) -> capnp::Result<any_pointer::Reader<'_>> {
            self.inner.get_body_as_reader()
        }
        fn send(
            self: Box<Self>,
        ) -> (
            Promise<(), Error>,
            Rc<capnp::message::Builder<capnp::message::HeapAllocator>>,
        ) {
            let (promise, message) = self.inner.send();
            let segments = message.get_segments_for_output().len();
            self.recorded
                .borrow_mut()
                .sent_segment_counts
                .push(segments);
            (promise, message)
        }
        fn take(self: Box<Self>) -> capnp::message::Builder<capnp::message::HeapAllocator> {
            self.inner.take()
        }
        fn size_in_words(&self) -> usize {
            self.inner.size_in_words()
        }
    }

    fn new_connection_state() -> (
        TaskSet<Error>,
        Rc<ConnectionState<Side>>,
        Rc<RefCell<Recorded>>,
    ) {
        let mut network = crate::twoparty::VatNetwork::new(
            futures::io::Cursor::new(Vec::<u8>::new()),
            futures::io::Cursor::new(Vec::<u8>::new()),
            Side::Client,
            Default::default(),
        );
        let recorded = Rc::new(RefCell::new(Recorded::default()));
        let connection = RecordingConnection {
            inner: network.connect(Side::Server).unwrap(),
            recorded: recorded.clone(),
        };
        let (disconnect, _disconnected) = oneshot::channel();
        let (tasks, state) = ConnectionState::new(
            broken::new_cap(Error::failed("unused bootstrap".into())),
            Box::new(connection),
            disconnect,
        );
        (tasks, state, recorded)
    }

    fn first_segment_words_for(size_hint: Option<capnp::MessageSize>) -> u32 {
        let (_tasks, state, recorded) = new_connection_state();
        let target = ConnectionState::import(&state, 7, false);
        let _request = target.new_call(0, 0, size_hint);
        let words = recorded.borrow().first_segment_words.clone();
        assert_eq!(words.len(), 1);
        words[0]
    }

    // Expected sizes follow the C++ implementation's `firstSegmentSize()` for an RPC call:
    // the hint, 4 words per capability plus the cap table's list tag, plus 31 words for the
    // Call envelope (root pointer, Message, Call, Payload, MessageTarget, PromisedAnswer
    // and 16 words of pipeline ops), with the hint itself capped at 2^20 words.

    #[test]
    fn call_without_size_hint_keeps_the_default_first_segment() {
        assert_eq!(first_segment_words_for(None), 1024);
    }

    #[test]
    fn call_first_segment_is_sized_from_its_hint() {
        let hint = |word_count, cap_count| {
            Some(capnp::MessageSize {
                word_count,
                cap_count,
            })
        };
        assert_eq!(first_segment_words_for(hint(0, 0)), 31);
        assert_eq!(first_segment_words_for(hint(100, 0)), 131);
        assert_eq!(first_segment_words_for(hint(100, 2)), 140);
    }

    #[test]
    fn call_size_hint_is_capped() {
        let hint = |word_count, cap_count| {
            Some(capnp::MessageSize {
                word_count,
                cap_count,
            })
        };
        let capped = (1 << 20) + 31;
        assert_eq!(first_segment_words_for(hint(u64::MAX, 1)), capped);
        assert_eq!(first_segment_words_for(hint(0, u32::MAX)), capped);
    }

    /// A capability from outside the connection that records the size hint of each call
    /// made on it.
    struct HintRecordingHook {
        inner: Box<dyn ClientHook>,
        hints: Rc<RefCell<Vec<Option<capnp::MessageSize>>>>,
    }

    impl ClientHook for HintRecordingHook {
        fn add_ref(&self) -> Box<dyn ClientHook> {
            Box::new(Self {
                inner: self.inner.add_ref(),
                hints: self.hints.clone(),
            })
        }
        fn new_call(
            &self,
            interface: u64,
            method: u16,
            hint: Option<capnp::MessageSize>,
        ) -> capnp::capability::Request<any_pointer::Owned, any_pointer::Owned> {
            self.hints.borrow_mut().push(hint);
            self.inner.new_call(interface, method, hint)
        }
        fn call(
            &self,
            interface: u64,
            method: u16,
            params: Box<dyn ParamsHook>,
            results: Box<dyn ResultsHook>,
        ) -> Promise<(), Error> {
            self.inner.call(interface, method, params, results)
        }
        fn get_brand(&self) -> usize {
            self.inner.get_brand()
        }
        fn get_ptr(&self) -> usize {
            self.inner.get_ptr()
        }
        fn get_resolved(&self) -> Option<Box<dyn ClientHook>> {
            None
        }
        fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, Error>> {
            None
        }
        fn when_resolved(&self) -> Promise<(), Error> {
            default_when_resolved_impl(self)
        }
    }

    /// Builds a call with 1000 words of params on an imported promise, resolves the promise
    /// to a capability outside the connection, then sends the call, which makes the RPC
    /// system redirect it. Returns the size hints the redirected call was made with.
    fn hints_for_redirected_call(streaming: bool) -> Vec<Option<capnp::MessageSize>> {
        let (_tasks, state, _recorded) = new_connection_state();
        let promise = ConnectionState::import(&state, 7, true);
        let mut request = promise.new_call(0, 0, None);
        request.get().initn_as::<capnp::data::Builder>(8 * 1000);

        let hints = Rc::new(RefCell::new(Vec::new()));
        let resolution = Box::new(HintRecordingHook {
            inner: broken::new_cap(Error::failed("unused".into())),
            hints: hints.clone(),
        });
        let promise_client = state.imports.borrow().slots[&7]
            .promise_client_to_resolve
            .as_ref()
            .and_then(Weak::upgrade)
            .unwrap();
        promise_client.borrow_mut().resolve(Ok(resolution));

        if streaming {
            drop(request.hook.send_streaming());
        } else {
            drop(request.send());
        }
        hints.take()
    }

    #[test]
    fn redirected_call_passes_its_params_size_on() {
        let expected = Some(capnp::MessageSize {
            word_count: 1000,
            cap_count: 0,
        });
        assert_eq!(hints_for_redirected_call(false), [expected]);
        assert_eq!(hints_for_redirected_call(true), [expected]);
    }

    #[test]
    fn hinted_call_whose_params_fill_the_hint_is_sent_in_one_segment() {
        const PARAMS_BYTES: u32 = 8 * 1000;
        let (_tasks, state, recorded) = new_connection_state();
        let target = ConnectionState::import(&state, 7, false);
        let mut request = target.new_call(
            0,
            0,
            Some(capnp::MessageSize {
                word_count: u64::from(PARAMS_BYTES / 8),
                cap_count: 0,
            }),
        );
        request.get().initn_as::<capnp::data::Builder>(PARAMS_BYTES);
        drop(request.send());
        assert_eq!(recorded.borrow().sent_segment_counts, [1]);
    }
}
