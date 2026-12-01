//! Capability membranes.
//!
//! In capability theory, a "membrane" is a wrapper around a capability that (usually) forwards
//! calls while recursively wrapping capabilities passed in those calls in the same membrane.
//! When a capability passes across a membrane in one direction and then passes back across the
//! same membrane in the opposite direction, it is unwrapped rather than double-wrapped.
//!
//! This mirrors `capnp/membrane.h` in the C++ Cap'n Proto implementation.

use std::any::Any;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use capnp::capability::{Client, FromClientHook, Promise, RemotePromise, Request, Response};
use capnp::private::capability::{
    ClientHook, ParamsHook, PipelineHook, PipelineOp, RequestHook, ResponseHook, ResultsHook,
};
use capnp::private::layout::{CapTable, CapTableReader, CapTableTransform};
use capnp::traits::Imbue;
use capnp::{Error, MessageSize, any_pointer};
use futures::FutureExt;

use crate::broken;

static MEMBRANE_BRAND_ANCHOR: u8 = 0;

fn membrane_brand() -> usize {
    &MEMBRANE_BRAND_ANCHOR as *const u8 as usize
}

/// Defines a policy for a capability membrane, allowing calls crossing the membrane to be
/// passed through, redirected, or rejected, and optionally allowing the membrane to be revoked.
pub trait MembranePolicy: 'static {
    /// Called for an inbound call (originating "outside" the membrane, destined for an object
    /// "inside" the membrane).
    ///
    /// - Return `Ok(None)` to allow the call to proceed to the destination, automatically wrapping
    ///   all capabilities in the parameters and results in the membrane.
    /// - Return `Ok(Some(redirect))` to redirect the call to `redirect` (treated as outside the
    ///   membrane; params and results are not auto-wrapped).
    /// - Return `Err(e)` to fail the call with `e`.
    fn inbound_call(
        &self,
        interface_id: u64,
        method_id: u16,
        target: Client,
    ) -> capnp::Result<Option<Client>>;

    /// Like [`inbound_call`](Self::inbound_call), but applies to calls originating *inside* the
    /// membrane and terminating *outside*.
    ///
    /// It is strongly recommended that `outbound_call` returns `Ok(None)` in the same cases as
    /// `inbound_call`, so that promise resolution across the membrane behaves consistently.
    fn outbound_call(
        &self,
        interface_id: u64,
        method_id: u16,
        target: Client,
    ) -> capnp::Result<Option<Client>>;

    /// Optional revocation signal. If this returns `Some(promise)`, the promise should only ever
    /// reject (resolve to `Err(e)`); resolving to `Ok(())` is treated as an error.
    ///
    /// When the promise rejects, wrapped capabilities break with that error and in-flight calls
    /// are canceled. Subsequent calls still invoke `inbound_call`/`outbound_call`, with `target`
    /// replaced by a broken capability carrying the revocation error.
    fn on_revoked(&self) -> Option<Promise<(), Error>> {
        None
    }

    /// If this returns `true`, then when `inbound_call` or `outbound_call` returns a redirect
    /// for a capability that is still an unresolved promise, the membrane waits for the promise
    /// to resolve before redirecting (in case it resolves to a capability on the other side of
    /// the membrane).
    fn should_resolve_before_redirecting(&self) -> bool {
        false
    }

    /// Called when an external capability crosses into the membrane.
    ///
    /// The default implementation wraps `external` in a reverse membrane hook.
    fn import_external(&self, external: Client, membrane: &Membrane) -> Client {
        membrane.default_import_external(external)
    }

    /// Called when an internal capability crosses out of the membrane.
    ///
    /// The default implementation wraps `internal` in a forward membrane hook.
    fn export_internal(&self, internal: Client, membrane: &Membrane) -> Client {
        membrane.default_export_internal(internal)
    }

    /// Called on the root policy when an internal capability previously exported through
    /// `export_policy` is re-imported through `import_policy`.
    ///
    /// The default implementation returns `internal` unwrapped.
    fn import_internal(
        &self,
        internal: Client,
        _export_policy: &Membrane,
        _import_policy: &Membrane,
    ) -> Client {
        internal
    }

    /// Called on the root policy when an external capability previously imported through
    /// `import_policy` is re-exported through `export_policy`.
    ///
    /// The default implementation returns `external` unwrapped.
    fn export_external(
        &self,
        external: Client,
        _import_policy: &Membrane,
        _export_policy: &Membrane,
    ) -> Client {
        external
    }
}

type SharedRevoke = futures::future::Shared<Promise<(), Error>>;

struct PolicyState {
    policy: Box<dyn MembranePolicy>,
    root: Option<Rc<PolicyState>>,
    revoked_future: Option<SharedRevoke>,
    revoked_error: RefCell<Option<Error>>,
    wrappers: RefCell<HashMap<usize, Weak<MembraneClientInner>>>,
    reverse_wrappers: RefCell<HashMap<usize, Weak<MembraneClientInner>>>,
}

impl PolicyState {
    fn new(policy: Box<dyn MembranePolicy>, root: Option<Rc<PolicyState>>) -> Rc<Self> {
        let revoked_future = policy.on_revoked().map(|p| p.shared());
        Rc::new(Self {
            policy,
            root,
            revoked_future,
            revoked_error: RefCell::new(None),
            wrappers: RefCell::new(HashMap::new()),
            reverse_wrappers: RefCell::new(HashMap::new()),
        })
    }

    fn root_state(self: &Rc<Self>) -> Rc<Self> {
        self.root.clone().unwrap_or_else(|| self.clone())
    }

    fn same_root(self: &Rc<Self>, other: &Rc<Self>) -> bool {
        Rc::ptr_eq(&self.root_state(), &other.root_state())
    }

    fn check_revoked(&self) -> Option<Error> {
        if let Some(err) = self.revoked_error.borrow().as_ref() {
            return Some(err.clone());
        }
        if let Some(ref fut) = self.revoked_future {
            if let Some(res) = fut.clone().now_or_never() {
                let err = match res {
                    Err(e) => e,
                    Ok(()) => {
                        Error::failed("on_revoked() promise resolved; it should only reject".into())
                    }
                };
                *self.revoked_error.borrow_mut() = Some(err.clone());
                return Some(err);
            }
        }
        None
    }

    fn revoked_future(&self) -> Option<SharedRevoke> {
        self.revoked_future.clone()
    }
}

async fn race_with_revoked<T>(
    fut: impl std::future::Future<Output = capnp::Result<T>>,
    revoked: Option<SharedRevoke>,
) -> capnp::Result<T> {
    let Some(revoked) = revoked else {
        return fut.await;
    };
    let fut = std::pin::pin!(fut);
    let revoked = std::pin::pin!(revoked);
    match futures::future::select(fut, revoked).await {
        futures::future::Either::Left((res, _)) => res,
        futures::future::Either::Right((rev_res, _)) => match rev_res {
            Err(e) => Err(e),
            Ok(()) => Err(Error::failed(
                "on_revoked() promise resolved; it should only reject".into(),
            )),
        },
    }
}

/// A handle to a [`MembranePolicy`] together with its internal wrapper cache.
///
/// Cloning a `Membrane` produces another handle to the same membrane (sharing identity and
/// wrapper caches so capabilities passing out and back in are properly unwrapped).
#[derive(Clone)]
pub struct Membrane {
    state: Rc<PolicyState>,
}

impl Membrane {
    /// Creates a new membrane from the given [`MembranePolicy`].
    pub fn new<P: MembranePolicy>(policy: P) -> Self {
        Self {
            state: PolicyState::new(Box::new(policy), None),
        }
    }

    /// Creates a child membrane sharing the same root policy as `root`.
    ///
    /// Capabilities exported through one membrane and re-imported through another membrane with
    /// the same root will be unwrapped via the root policy's [`MembranePolicy::import_internal`]
    /// or [`MembranePolicy::export_external`].
    pub fn with_root<P: MembranePolicy>(policy: P, root: &Membrane) -> Self {
        Self {
            state: PolicyState::new(Box::new(policy), Some(root.state.root_state())),
        }
    }

    /// Returns a reference-equality identifier for this membrane instance.
    pub fn id(&self) -> usize {
        Rc::as_ptr(&self.state) as usize
    }

    /// Wraps `inner` in this membrane. `inner` is considered "inside" the membrane, while the
    /// returned capability is intended for use "outside" the membrane.
    pub fn wrap<C: FromClientHook>(&self, inner: C) -> C {
        C::new(wrap_client_hook(
            inner.into_client_hook(),
            &self.state,
            false,
        ))
    }

    /// Like [`wrap`](Self::wrap), but treats `outer` as "outside" the membrane and returns a
    /// capability appropriate for use "inside".
    pub fn reverse_wrap<C: FromClientHook>(&self, outer: C) -> C {
        C::new(wrap_client_hook(
            outer.into_client_hook(),
            &self.state,
            true,
        ))
    }

    /// Copies a Cap'n Proto value from `from` ("outside" the membrane) into `to` ("inside" the
    /// membrane), applying the reverse membrane to any capabilities contained within `from`.
    pub fn copy_into_membrane(
        &self,
        from: any_pointer::Reader<'_>,
        mut to: any_pointer::Builder<'_>,
    ) -> capnp::Result<()> {
        let cap_table = StackMembraneCapTableReader {
            inner: from.get_cap_table(),
            state: &self.state,
            reverse: true,
        };
        to.set_as(from.with_cap_table(&cap_table))
    }

    /// Copies a Cap'n Proto value from `from` ("inside" the membrane) into `to` ("outside" the
    /// membrane), applying the membrane to any capabilities contained within `from`.
    pub fn copy_out_of_membrane(
        &self,
        from: any_pointer::Reader<'_>,
        mut to: any_pointer::Builder<'_>,
    ) -> capnp::Result<()> {
        let cap_table = StackMembraneCapTableReader {
            inner: from.get_cap_table(),
            state: &self.state,
            reverse: false,
        };
        to.set_as(from.with_cap_table(&cap_table))
    }

    /// Default implementation of [`MembranePolicy::import_external`].
    pub fn default_import_external(&self, external: Client) -> Client {
        Client::new(MembraneClient::create(
            external.into_client_hook(),
            self.state.clone(),
            true,
        ))
    }

    /// Default implementation of [`MembranePolicy::export_internal`].
    pub fn default_export_internal(&self, internal: Client) -> Client {
        Client::new(MembraneClient::create(
            internal.into_client_hook(),
            self.state.clone(),
            false,
        ))
    }
}

/// Wraps `inner` in the given membrane. Convenience wrapper around [`Membrane::wrap`].
pub fn membrane<C: FromClientHook>(inner: C, membrane: &Membrane) -> C {
    membrane.wrap(inner)
}

/// Reverse-wraps `outer` in the given membrane. Convenience wrapper around
/// [`Membrane::reverse_wrap`].
pub fn reverse_membrane<C: FromClientHook>(outer: C, membrane: &Membrane) -> C {
    membrane.reverse_wrap(outer)
}

// =======================================================================================
// CapTable wrappers

struct StackMembraneCapTableReader<'a> {
    inner: &'a dyn CapTableReader,
    state: &'a Rc<PolicyState>,
    reverse: bool,
}

impl CapTableReader for StackMembraneCapTableReader<'_> {
    fn len(&self) -> usize {
        self.inner.len()
    }

    fn extract_cap(&self, index: usize) -> Option<Box<dyn ClientHook>> {
        self.inner
            .extract_cap(index)
            .map(|cap| wrap_client_hook(cap, self.state, self.reverse))
    }
}

struct MembraneCapTransform {
    state: Rc<PolicyState>,
    reverse: bool,
}

impl CapTableTransform for MembraneCapTransform {
    fn on_extract(&self, cap: Box<dyn ClientHook>) -> Box<dyn ClientHook> {
        wrap_client_hook(cap, &self.state, self.reverse)
    }

    fn on_inject(&self, cap: Box<dyn ClientHook>) -> Box<dyn ClientHook> {
        wrap_client_hook(cap, &self.state, !self.reverse)
    }
}

fn wrap_cap_table_reader(
    inner: &dyn CapTableReader,
    state: &Rc<PolicyState>,
    reverse: bool,
) -> CapTable {
    let mut caps = Vec::with_capacity(inner.len());
    for i in 0..inner.len() {
        caps.push(
            inner
                .extract_cap(i)
                .map(|cap| wrap_client_hook(cap, state, reverse)),
        );
    }
    CapTable::from_vec(caps)
}

// =======================================================================================
// PipelineHook / ResponseHook / ParamsHook / ResultsHook / RequestHook wrappers

struct MembranePipeline {
    inner: Box<dyn PipelineHook>,
    state: Rc<PolicyState>,
    reverse: bool,
}

impl MembranePipeline {
    fn new(inner: Box<dyn PipelineHook>, state: Rc<PolicyState>, reverse: bool) -> Self {
        Self {
            inner,
            state,
            reverse,
        }
    }
}

impl PipelineHook for MembranePipeline {
    fn add_ref(&self) -> Box<dyn PipelineHook> {
        Box::new(Self {
            inner: self.inner.add_ref(),
            state: self.state.clone(),
            reverse: self.reverse,
        })
    }

    fn get_pipelined_cap(&self, ops: &[PipelineOp]) -> Box<dyn ClientHook> {
        wrap_client_hook(self.inner.get_pipelined_cap(ops), &self.state, self.reverse)
    }

    fn get_pipelined_cap_move(&self, ops: Vec<PipelineOp>) -> Box<dyn ClientHook> {
        wrap_client_hook(
            self.inner.get_pipelined_cap_move(ops),
            &self.state,
            self.reverse,
        )
    }
}

struct MembraneResponse {
    inner: Box<dyn ResponseHook>,
    state: Rc<PolicyState>,
    reverse: bool,
    wrapped_caps: OnceCell<CapTable>,
}

impl MembraneResponse {
    fn new(inner: Box<dyn ResponseHook>, state: Rc<PolicyState>, reverse: bool) -> Self {
        Self {
            inner,
            state,
            reverse,
            wrapped_caps: OnceCell::new(),
        }
    }
}

impl ResponseHook for MembraneResponse {
    fn get(&self) -> capnp::Result<any_pointer::Reader<'_>> {
        let mut reader = self.inner.get()?;
        let inner_ct = reader.get_cap_table();
        if !inner_ct.is_empty() {
            let caps = self
                .wrapped_caps
                .get_or_init(|| wrap_cap_table_reader(inner_ct, &self.state, self.reverse));
            reader.imbue(caps);
        }
        Ok(reader)
    }
}

struct MembraneParams {
    inner: Box<dyn ParamsHook>,
    state: Rc<PolicyState>,
    reverse: bool,
    wrapped_caps: OnceCell<CapTable>,
}

impl MembraneParams {
    fn new(inner: Box<dyn ParamsHook>, state: Rc<PolicyState>, reverse: bool) -> Self {
        Self {
            inner,
            state,
            reverse,
            wrapped_caps: OnceCell::new(),
        }
    }
}

impl ParamsHook for MembraneParams {
    fn get(&self) -> capnp::Result<any_pointer::Reader<'_>> {
        let mut reader = self.inner.get()?;
        let inner_ct = reader.get_cap_table();
        if !inner_ct.is_empty() {
            let caps = self
                .wrapped_caps
                .get_or_init(|| wrap_cap_table_reader(inner_ct, &self.state, self.reverse));
            reader.imbue(caps);
        }
        Ok(reader)
    }
}

struct MembraneResults {
    inner: Option<Box<dyn ResultsHook>>,
    state: Rc<PolicyState>,
    reverse: bool,
    transform: Rc<dyn CapTableTransform>,
    transform_installed: bool,
}

impl MembraneResults {
    fn new(inner: Box<dyn ResultsHook>, state: Rc<PolicyState>, reverse: bool) -> Self {
        let transform = Rc::new(MembraneCapTransform {
            state: state.clone(),
            reverse,
        });
        Self {
            inner: Some(inner),
            state,
            reverse,
            transform,
            transform_installed: false,
        }
    }

    fn uninstall_transform(&mut self) {
        if self.transform_installed {
            if let Some(inner) = self.inner.as_mut() {
                if let Ok(mut builder) = inner.get() {
                    if let Some(ct) = builder.get_cap_table_mut() {
                        ct.pop_transform();
                    }
                }
            }
            self.transform_installed = false;
        }
    }
}

impl Drop for MembraneResults {
    fn drop(&mut self) {
        self.uninstall_transform();
    }
}

impl ResultsHook for MembraneResults {
    fn get(&mut self) -> capnp::Result<any_pointer::Builder<'_>> {
        let inner = self
            .inner
            .as_mut()
            .expect("MembraneResults inner already taken");
        let mut builder = inner.get()?;
        if !self.transform_installed {
            if let Some(ct) = builder.get_cap_table_mut() {
                ct.push_transform(self.transform.clone());
                self.transform_installed = true;
            }
        }
        Ok(builder)
    }

    fn set_pipeline(&mut self) -> capnp::Result<()> {
        self.inner
            .as_mut()
            .expect("MembraneResults inner already taken")
            .set_pipeline()
    }

    fn allow_cancellation(&self) {
        self.inner
            .as_ref()
            .expect("MembraneResults inner already taken")
            .allow_cancellation()
    }

    fn tail_call(mut self: Box<Self>, request: Box<dyn RequestHook>) -> Promise<(), Error> {
        self.uninstall_transform();
        let inner = self
            .inner
            .take()
            .expect("MembraneResults inner already taken");
        let wrapped = MembraneRequest::wrap(request, &self.state, !self.reverse);
        inner.tail_call(wrapped)
    }

    fn direct_tail_call(
        mut self: Box<Self>,
        request: Box<dyn RequestHook>,
    ) -> (Promise<(), Error>, Box<dyn PipelineHook>) {
        self.uninstall_transform();
        let inner = self
            .inner
            .take()
            .expect("MembraneResults inner already taken");
        let wrapped = MembraneRequest::wrap(request, &self.state, !self.reverse);
        let (promise, pipeline) = inner.direct_tail_call(wrapped);
        (
            promise,
            Box::new(MembranePipeline::new(
                pipeline,
                self.state.clone(),
                self.reverse,
            )),
        )
    }
}

struct MembraneRequest {
    inner: Box<dyn RequestHook>,
    state: Rc<PolicyState>,
    reverse: bool,
    transform: Rc<dyn CapTableTransform>,
    transform_installed: bool,
}

impl MembraneRequest {
    fn wrap(
        inner: Box<dyn RequestHook>,
        state: &Rc<PolicyState>,
        reverse: bool,
    ) -> Box<dyn RequestHook> {
        if (&*inner as &dyn Any)
            .downcast_ref::<Self>()
            .is_some_and(|other| Rc::ptr_eq(&other.state, state) && other.reverse == !reverse)
        {
            let any: Box<dyn Any> = inner;
            let mut other = any.downcast::<Self>().expect("downcast verified above");
            if other.transform_installed {
                if let Some(ct) = other.inner.get().get_cap_table_mut() {
                    ct.pop_transform();
                }
            }
            return other.inner;
        }

        let transform = Rc::new(MembraneCapTransform {
            state: state.clone(),
            reverse,
        });
        Box::new(Self {
            inner,
            state: state.clone(),
            reverse,
            transform,
            transform_installed: false,
        })
    }
}

impl RequestHook for MembraneRequest {
    fn get(&mut self) -> any_pointer::Builder<'_> {
        let mut builder = self.inner.get();
        if !self.transform_installed {
            if let Some(ct) = builder.get_cap_table_mut() {
                ct.push_transform(self.transform.clone());
                self.transform_installed = true;
            }
        }
        builder
    }

    fn get_brand(&self) -> usize {
        membrane_brand()
    }

    fn send(self: Box<Self>) -> RemotePromise<any_pointer::Owned> {
        let Self {
            mut inner,
            state,
            reverse,
            transform_installed,
            ..
        } = *self;
        if transform_installed {
            if let Some(ct) = inner.get().get_cap_table_mut() {
                ct.pop_transform();
            }
        }

        let RemotePromise { promise, pipeline } = inner.send();

        let new_pipeline =
            pipeline.map_hook(|hook| Box::new(MembranePipeline::new(hook, state.clone(), reverse)));
        let revoked = state.revoked_future();

        let new_promise = Promise::from_future(race_with_revoked(
            async move {
                let response = promise.await?;
                Ok(Response::new(Box::new(MembraneResponse::new(
                    response.into_hook(),
                    state,
                    reverse,
                ))))
            },
            revoked,
        ));

        RemotePromise {
            promise: new_promise,
            pipeline: new_pipeline,
        }
    }

    fn send_streaming(self: Box<Self>) -> Promise<(), Error> {
        let Self {
            mut inner,
            state,
            transform_installed,
            ..
        } = *self;
        if transform_installed {
            if let Some(ct) = inner.get().get_cap_table_mut() {
                ct.pop_transform();
            }
        }
        let revoked = state.revoked_future();
        let promise = inner.send_streaming();
        Promise::from_future(race_with_revoked(promise, revoked))
    }

    fn tail_send(self: Box<Self>) -> Option<(u32, Promise<(), Error>, Box<dyn PipelineHook>)> {
        let Self {
            mut inner,
            state,
            reverse,
            transform_installed,
            ..
        } = *self;
        if transform_installed {
            if let Some(ct) = inner.get().get_cap_table_mut() {
                ct.pop_transform();
            }
        }

        let (question_id, promise, pipeline) = inner.tail_send()?;
        let revoked = state.revoked_future();
        Some((
            question_id,
            Promise::from_future(race_with_revoked(promise, revoked)),
            Box::new(MembranePipeline::new(pipeline, state, reverse)),
        ))
    }
}

// =======================================================================================
// ClientHook wrapper

struct MembraneClientInner {
    inner: RefCell<Box<dyn ClientHook>>,
    original_inner_ptr: usize,
    policy: Rc<PolicyState>,
    reverse: bool,
    resolved: RefCell<Option<Box<dyn ClientHook>>>,
}

impl Drop for MembraneClientInner {
    fn drop(&mut self) {
        let self_ptr = self as *const Self as usize;
        let wrappers = if self.reverse {
            &self.policy.reverse_wrappers
        } else {
            &self.policy.wrappers
        };
        let mut map = wrappers.borrow_mut();
        if let Some(entry) = map.get(&self.original_inner_ptr) {
            if entry.as_ptr() as usize == self_ptr {
                map.remove(&self.original_inner_ptr);
            }
        }
    }
}

impl MembraneClientInner {
    fn check_revoked(&self) {
        if let Some(err) = self.policy.check_revoked() {
            *self.inner.borrow_mut() = broken::new_cap(err);
            *self.resolved.borrow_mut() = None;
        }
    }
}

struct MembraneClient {
    shared: Rc<MembraneClientInner>,
}

impl MembraneClient {
    fn create(
        inner: Box<dyn ClientHook>,
        policy: Rc<PolicyState>,
        reverse: bool,
    ) -> Box<dyn ClientHook> {
        let original_inner_ptr = inner.get_ptr();
        let effective_inner = match policy.check_revoked() {
            Some(err) => broken::new_cap(err),
            None => inner,
        };
        let shared = Rc::new(MembraneClientInner {
            inner: RefCell::new(effective_inner),
            original_inner_ptr,
            policy: policy.clone(),
            reverse,
            resolved: RefCell::new(None),
        });
        let weak = Rc::downgrade(&shared);
        let wrappers = if reverse {
            &policy.reverse_wrappers
        } else {
            &policy.wrappers
        };
        wrappers.borrow_mut().insert(original_inner_ptr, weak);
        Box::new(Self { shared })
    }
}

fn wrap_client_hook(
    cap: Box<dyn ClientHook>,
    policy: &Rc<PolicyState>,
    reverse: bool,
) -> Box<dyn ClientHook> {
    if let Some(other_client) = (&*cap as &dyn Any).downcast_ref::<MembraneClient>() {
        let other = &other_client.shared;
        if other.policy.same_root(policy) && other.reverse == !reverse {
            // Capability that passed across the membrane one way is now passing back the
            // other way. Unwrap it rather than double-wrap it.
            other.check_revoked();
            let unwrapped = Client::new(other.inner.borrow().add_ref());
            let root = policy.root_state();
            let other_m = Membrane {
                state: other.policy.clone(),
            };
            let this_m = Membrane {
                state: policy.clone(),
            };
            let result = if reverse {
                root.policy.import_internal(unwrapped, &other_m, &this_m)
            } else {
                root.policy.export_external(unwrapped, &other_m, &this_m)
            };
            return result.into_client_hook();
        }
    }

    let cap_ptr = cap.get_ptr();
    let cached = {
        let wrappers = if reverse {
            &policy.reverse_wrappers
        } else {
            &policy.wrappers
        };
        wrappers.borrow().get(&cap_ptr).and_then(Weak::upgrade)
    };
    if let Some(existing) = cached {
        return Box::new(MembraneClient { shared: existing });
    }

    let m = Membrane {
        state: policy.clone(),
    };
    let result = if reverse {
        policy.policy.import_external(Client::new(cap), &m)
    } else {
        policy.policy.export_internal(Client::new(cap), &m)
    };
    result.into_client_hook()
}

impl ClientHook for MembraneClient {
    fn add_ref(&self) -> Box<dyn ClientHook> {
        Box::new(Self {
            shared: self.shared.clone(),
        })
    }

    fn new_call(
        &self,
        interface_id: u64,
        method_id: u16,
        size_hint: Option<MessageSize>,
    ) -> Request<any_pointer::Owned, any_pointer::Owned> {
        self.shared.check_revoked();

        if let Some(resolved) = self.shared.resolved.borrow().as_ref() {
            let resolved = resolved.add_ref();
            return resolved.new_call(interface_id, method_id, size_hint);
        }

        let target = Client::new(self.shared.inner.borrow().add_ref());
        let redirect = if self.shared.reverse {
            self.shared
                .policy
                .policy
                .outbound_call(interface_id, method_id, target)
        } else {
            self.shared
                .policy
                .policy
                .inbound_call(interface_id, method_id, target)
        };

        match redirect {
            Err(e) => Request::new(Box::new(broken::Request::new(e, size_hint))),
            Ok(Some(r)) => {
                if self
                    .shared
                    .policy
                    .policy
                    .should_resolve_before_redirecting()
                {
                    if let Some(p) = self.when_more_resolved() {
                        let keep_alive = self.shared.clone();
                        let deferred: Box<dyn ClientHook> = crate::new_future_client(async move {
                            let _keep_alive = keep_alive;
                            p.await
                        });
                        return deferred.new_call(interface_id, method_id, size_hint);
                    }
                }
                r.into_client_hook()
                    .new_call(interface_id, method_id, size_hint)
            }
            Ok(None) => {
                let inner = self.shared.inner.borrow().add_ref();
                let req = inner.new_call(interface_id, method_id, size_hint);
                Request::new(MembraneRequest::wrap(
                    req.hook,
                    &self.shared.policy,
                    self.shared.reverse,
                ))
            }
        }
    }

    fn call(
        &self,
        interface_id: u64,
        method_id: u16,
        params: Box<dyn ParamsHook>,
        results: Box<dyn ResultsHook>,
    ) -> Promise<(), Error> {
        self.shared.check_revoked();

        if let Some(resolved) = self.shared.resolved.borrow().as_ref() {
            let resolved = resolved.add_ref();
            return resolved.call(interface_id, method_id, params, results);
        }

        let target = Client::new(self.shared.inner.borrow().add_ref());
        let redirect = if self.shared.reverse {
            self.shared
                .policy
                .policy
                .outbound_call(interface_id, method_id, target)
        } else {
            self.shared
                .policy
                .policy
                .inbound_call(interface_id, method_id, target)
        };

        match redirect {
            Err(e) => Promise::err(e),
            Ok(Some(r)) => {
                if self
                    .shared
                    .policy
                    .policy
                    .should_resolve_before_redirecting()
                {
                    if let Some(p) = self.when_more_resolved() {
                        let keep_alive = self.shared.clone();
                        let deferred: Box<dyn ClientHook> = crate::new_future_client(async move {
                            let _keep_alive = keep_alive;
                            p.await
                        });
                        return deferred.call(interface_id, method_id, params, results);
                    }
                }
                r.into_client_hook()
                    .call(interface_id, method_id, params, results)
            }
            Ok(None) => {
                let inner = self.shared.inner.borrow().add_ref();
                let state = self.shared.policy.clone();
                let reverse = self.shared.reverse;
                // `!reverse` because params/results cross in the opposite direction.
                let wrapped_params = Box::new(MembraneParams::new(params, state.clone(), !reverse));
                let wrapped_results =
                    Box::new(MembraneResults::new(results, state.clone(), !reverse));
                let promise = inner.call(interface_id, method_id, wrapped_params, wrapped_results);
                let revoked = state.revoked_future();
                Promise::from_future(race_with_revoked(promise, revoked))
            }
        }
    }

    fn get_brand(&self) -> usize {
        membrane_brand()
    }

    fn get_ptr(&self) -> usize {
        Rc::as_ptr(&self.shared) as usize
    }

    fn get_resolved(&self) -> Option<Box<dyn ClientHook>> {
        self.shared.check_revoked();

        if let Some(resolved) = self.shared.resolved.borrow().as_ref() {
            return Some(resolved.add_ref());
        }

        let new_inner = self.shared.inner.borrow().get_resolved()?;
        let wrapped = wrap_client_hook(new_inner, &self.shared.policy, self.shared.reverse);
        let result = wrapped.add_ref();
        *self.shared.resolved.borrow_mut() = Some(wrapped);
        Some(result)
    }

    fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, Error>> {
        self.shared.check_revoked();

        if let Some(resolved) = self.shared.resolved.borrow().as_ref() {
            return Some(Promise::ok(resolved.add_ref()));
        }

        let inner_promise = self.shared.inner.borrow().when_more_resolved()?;
        let shared = self.shared.clone();
        let revoked = self.shared.policy.revoked_future();
        Some(Promise::from_future(async move {
            let new_inner = race_with_revoked(inner_promise, revoked).await?;
            // Re-check `resolved` in case `get_resolved()` or a concurrent
            // `when_more_resolved()` already resolved it while we yielded.
            if let Some(resolved) = shared.resolved.borrow().as_ref() {
                return Ok(resolved.add_ref());
            }
            let wrapped = wrap_client_hook(new_inner, &shared.policy, shared.reverse);
            let result = wrapped.add_ref();
            *shared.resolved.borrow_mut() = Some(wrapped);
            Ok(result)
        }))
    }

    fn when_resolved(&self) -> Promise<(), Error> {
        crate::rpc::default_when_resolved_impl(self)
    }
}
