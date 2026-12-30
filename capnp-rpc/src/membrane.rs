//! Capability membranes.
//!
//! In capability theory, a "membrane" is a wrapper around a capability that (usually) forwards
//! calls while recursively wrapping capabilities passed in those calls in the same membrane.
//! When a capability passes across a membrane in one direction and then passes back across the
//! same membrane in the opposite direction, it is unwrapped rather than double-wrapped.
//!
//! This mirrors `capnp/membrane.h` in the C++ Cap'n Proto implementation.

use std::any::Any;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Poll, Waker};

use capnp::capability::{Client, FromClientHook, Promise, RemotePromise, Request, Response};
use capnp::private::capability::{
    ClientHook, ParamsHook, PipelineHook, PipelineOp, RequestHook, ResponseHook, ResultsHook,
};
use capnp::private::layout::{CapTable, CapTableTransform};
use capnp::traits::{Imbue, Owned, SetterInput};
use capnp::{Error, MessageSize, any_pointer};
use futures::FutureExt;

use crate::broken;

static MEMBRANE_BRAND_ANCHOR: u8 = 0;

fn membrane_brand() -> usize {
    &MEMBRANE_BRAND_ANCHOR as *const u8 as usize
}

/// Defines a policy for a capability membrane, allowing calls crossing the membrane to be
/// passed through, redirected, or rejected, and optionally allowing the membrane to be revoked.
pub trait MembranePolicy: Any {
    /// Called for an inbound call (originating "outside" the membrane, destined for an object
    /// "inside" the membrane).
    ///
    /// - Return `Ok(None)` to allow the call to proceed to the destination, automatically wrapping
    ///   all capabilities in the parameters and results in the membrane.
    /// - Return `Ok(Some(redirect))` to redirect the call to `redirect` (treated as outside the
    ///   membrane; params and results are not auto-wrapped). The redirect capability can use
    ///   `membrane` (e.g. [`Membrane::copy_into_membrane`] / [`Membrane::copy_out_of_membrane`] /
    ///   [`Membrane::wrap`]) when forwarding parameters or results across the membrane.
    /// - Return `Err(e)` to fail the call with `e`.
    fn inbound_call(
        &self,
        interface_id: u64,
        method_id: u16,
        target: Client,
        membrane: &Membrane,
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
        membrane: &Membrane,
    ) -> capnp::Result<Option<Client>>;

    /// Optional revocation signal. Called once when the [`Membrane`] is constructed.
    ///
    /// If this returns `Some(promise)`, the promise should only ever reject (resolve to `Err(e)`);
    /// resolving to `Ok(())` is treated as an error.
    ///
    /// When the promise rejects (or when [`Membrane::revoke`] is called), wrapped capabilities
    /// drop their underlying capabilities and break with that error, and in-flight calls are
    /// canceled. Subsequent calls still invoke `inbound_call`/`outbound_call`, with `target`
    /// replaced by a broken capability carrying the revocation error.
    ///
    /// Note that because Rust has no ambient task executor, an `on_revoked()` promise is only
    /// observed while an in-flight call/resolution is polling it or when a capability in the
    /// membrane is next touched. Call [`Membrane::revoke`] if you need immediate synchronous
    /// teardown of idle wrapped capabilities.
    fn on_revoked(&self) -> Option<Promise<(), Error>> {
        None
    }

    /// If this returns `true`, then when `inbound_call` or `outbound_call` returns a redirect or
    /// an error for a capability that is still an unresolved promise, the membrane waits for the
    /// promise to resolve before redirecting or failing (in case it resolves to a capability on
    /// the other side of the membrane).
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
    next_waker_id: Cell<u64>,
    revoke_wakers: RefCell<HashMap<u64, Waker>>,
    all_clients: RefCell<HashMap<usize, Weak<MembraneClientInner>>>,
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
            next_waker_id: Cell::new(0),
            revoke_wakers: RefCell::new(HashMap::new()),
            all_clients: RefCell::new(HashMap::new()),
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

    fn next_waker_id(&self) -> u64 {
        let id = self.next_waker_id.get();
        self.next_waker_id.set(id.wrapping_add(1));
        id
    }

    fn revoke_all(&self, err: Error) {
        if self.revoked_error.borrow().is_some() {
            return;
        }
        *self.revoked_error.borrow_mut() = Some(err.clone());

        let wakers: Vec<Waker> = self
            .revoke_wakers
            .borrow_mut()
            .drain()
            .map(|(_, w)| w)
            .collect();
        self.wrappers.borrow_mut().clear();
        self.reverse_wrappers.borrow_mut().clear();
        let clients: Vec<Rc<MembraneClientInner>> = self
            .all_clients
            .borrow_mut()
            .drain()
            .filter_map(|(_, w)| w.upgrade())
            .collect();

        for client in clients {
            client.apply_revoked(err.clone());
        }
        for waker in wakers {
            waker.wake();
        }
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
                self.revoke_all(err.clone());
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
    fut: impl Future<Output = capnp::Result<T>>,
    state: &Rc<PolicyState>,
) -> capnp::Result<T> {
    if let Some(err) = state.check_revoked() {
        return Err(err);
    }

    struct WakerGuard {
        state: Rc<PolicyState>,
        id: Option<u64>,
    }

    impl Drop for WakerGuard {
        fn drop(&mut self) {
            if let Some(id) = self.id {
                self.state.revoke_wakers.borrow_mut().remove(&id);
            }
        }
    }

    let mut fut = std::pin::pin!(fut);
    let mut shared = state.revoked_future();
    let mut guard = WakerGuard {
        state: state.clone(),
        id: None,
    };

    futures::future::poll_fn(|cx| {
        if let Some(err) = guard.state.revoked_error.borrow().as_ref() {
            return Poll::Ready(Err(err.clone()));
        }
        if let Some(ref mut rev) = shared {
            if let Poll::Ready(res) = Pin::new(rev).poll(cx) {
                let err = match res {
                    Err(e) => e,
                    Ok(()) => {
                        Error::failed("on_revoked() promise resolved; it should only reject".into())
                    }
                };
                guard.state.revoke_all(err.clone());
                return Poll::Ready(Err(err));
            }
        }

        let poll_res = fut.as_mut().poll(cx);

        // Re-check in case polling `fut` synchronously triggered revocation.
        if let Some(err) = guard.state.check_revoked() {
            return Poll::Ready(Err(err));
        }

        if let Poll::Ready(res) = poll_res {
            return Poll::Ready(res);
        }

        let id = *guard.id.get_or_insert_with(|| guard.state.next_waker_id());
        guard
            .state
            .revoke_wakers
            .borrow_mut()
            .insert(id, cx.waker().clone());
        Poll::Pending
    })
    .await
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

    /// Returns a reference to the underlying policy if it has concrete type `P`.
    pub fn policy<P: MembranePolicy>(&self) -> Option<&P> {
        (&*self.state.policy as &dyn Any).downcast_ref::<P>()
    }

    /// Immediately revokes this membrane with `error`.
    ///
    /// All wrapped capabilities pointing across this membrane drop their underlying capabilities
    /// and break with `error`, and all in-flight calls across the membrane are canceled with
    /// `error`. Subsequent calls still invoke [`MembranePolicy::inbound_call`] /
    /// [`MembranePolicy::outbound_call`], with `target` replaced by a broken capability carrying
    /// `error`.
    ///
    /// If the membrane was already revoked (either via `revoke()` or
    /// [`MembranePolicy::on_revoked`]), this is a no-op.
    pub fn revoke(&self, error: Error) {
        self.state.revoke_all(error);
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

    /// Wraps a pipelined result in this membrane. `inner` is considered "inside" the membrane,
    /// while the returned pipeline is intended for use "outside" the membrane.
    pub fn wrap_pipeline(&self, inner: any_pointer::Pipeline) -> any_pointer::Pipeline {
        let state = self.state.clone();
        inner.map_hook(move |hook| Box::new(MembranePipeline::new(hook, state, false)))
    }

    /// Like [`wrap_pipeline`](Self::wrap_pipeline), but treats `outer` as "outside" the membrane
    /// and returns a pipeline appropriate for use "inside".
    pub fn reverse_wrap_pipeline(&self, outer: any_pointer::Pipeline) -> any_pointer::Pipeline {
        let state = self.state.clone();
        outer.map_hook(move |hook| Box::new(MembranePipeline::new(hook, state, true)))
    }

    /// Copies a Cap'n Proto value from `from` ("outside" the membrane) into `to` ("inside" the
    /// membrane), applying the reverse membrane to any capabilities contained within `from`.
    ///
    /// Accepts [`any_pointer::Reader`] as well as typed struct and list readers (any
    /// [`SetterInput<T>`]).
    pub fn copy_into_membrane<T: Owned>(
        &self,
        from: impl SetterInput<T>,
        mut to: any_pointer::Builder<'_>,
    ) -> capnp::Result<()> {
        // `from` is outside and `to` is inside: injected capabilities cross into the membrane
        // and must be reverse-wrapped (`on_inject` uses `!reverse`, so `reverse = false`).
        self.copy_with_transform(from, &mut to, false)
    }

    /// Copies a Cap'n Proto value from `from` ("inside" the membrane) into `to` ("outside" the
    /// membrane), applying the membrane to any capabilities contained within `from`.
    ///
    /// Accepts [`any_pointer::Reader`] as well as typed struct and list readers (any
    /// [`SetterInput<T>`]).
    pub fn copy_out_of_membrane<T: Owned>(
        &self,
        from: impl SetterInput<T>,
        mut to: any_pointer::Builder<'_>,
    ) -> capnp::Result<()> {
        // `from` is inside and `to` is outside: injected capabilities cross out of the membrane
        // and must be forward-wrapped (`on_inject` uses `!reverse`, so `reverse = true`).
        self.copy_with_transform(from, &mut to, true)
    }

    fn copy_with_transform<T: Owned>(
        &self,
        from: impl SetterInput<T>,
        to: &mut any_pointer::Builder<'_>,
        transform_reverse: bool,
    ) -> capnp::Result<()> {
        struct PopGuard<'a, 'b> {
            to: &'b mut any_pointer::Builder<'a>,
            pushed: bool,
        }

        impl Drop for PopGuard<'_, '_> {
            fn drop(&mut self) {
                if self.pushed {
                    if let Some(ct) = self.to.get_cap_table_mut() {
                        ct.pop_transform();
                    }
                }
            }
        }

        let pushed = if let Some(ct) = to.get_cap_table_mut() {
            ct.push_transform(Rc::new(MembraneCapTransform {
                state: self.state.clone(),
                reverse: transform_reverse,
            }));
            true
        } else {
            false
        };
        let guard = PopGuard { to, pushed };
        guard.to.set_as(from)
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
// CapTable transform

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
    transform: Rc<dyn CapTableTransform>,
    wrapped_caps: OnceCell<CapTable>,
}

impl MembraneResponse {
    fn new(inner: Box<dyn ResponseHook>, state: Rc<PolicyState>, reverse: bool) -> Self {
        let transform = Rc::new(MembraneCapTransform { state, reverse });
        Self {
            inner,
            transform,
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
                .get_or_init(|| inner_ct.with_transform(self.transform.clone()));
            reader.imbue(caps);
        }
        Ok(reader)
    }
}

struct MembraneParams {
    inner: Box<dyn ParamsHook>,
    transform: Rc<dyn CapTableTransform>,
    wrapped_caps: OnceCell<CapTable>,
}

impl MembraneParams {
    fn new(inner: Box<dyn ParamsHook>, state: Rc<PolicyState>, reverse: bool) -> Self {
        let transform = Rc::new(MembraneCapTransform { state, reverse });
        Self {
            inner,
            transform,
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
                .get_or_init(|| inner_ct.with_transform(self.transform.clone()));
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
        // Uninstall our transform before `inner.set_pipeline()` copies the results into the
        // early pipeline; otherwise `extract_cap()` would run `on_extract()` and unwrap the
        // capabilities that `on_inject()` had already wrapped.
        self.uninstall_transform();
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
    inner: Option<Box<dyn RequestHook>>,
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
            .is_some_and(|other| Rc::ptr_eq(&other.state, state) && other.reverse != reverse)
        {
            let any: Box<dyn Any> = inner;
            let mut other = any.downcast::<Self>().expect("downcast verified above");
            other.uninstall_transform();
            return other
                .inner
                .take()
                .expect("MembraneRequest inner already taken");
        }

        let transform = Rc::new(MembraneCapTransform {
            state: state.clone(),
            reverse,
        });
        Box::new(Self {
            inner: Some(inner),
            state: state.clone(),
            reverse,
            transform,
            transform_installed: false,
        })
    }

    fn uninstall_transform(&mut self) {
        if self.transform_installed {
            if let Some(inner) = self.inner.as_mut() {
                if let Some(ct) = inner.get().get_cap_table_mut() {
                    ct.pop_transform();
                }
            }
            self.transform_installed = false;
        }
    }
}

impl Drop for MembraneRequest {
    fn drop(&mut self) {
        self.uninstall_transform();
    }
}

impl RequestHook for MembraneRequest {
    fn get(&mut self) -> any_pointer::Builder<'_> {
        let inner = self
            .inner
            .as_mut()
            .expect("MembraneRequest inner already taken");
        let mut builder = inner.get();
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

    fn send(mut self: Box<Self>) -> RemotePromise<any_pointer::Owned> {
        self.uninstall_transform();
        let inner = self
            .inner
            .take()
            .expect("MembraneRequest inner already taken");
        let state = self.state.clone();
        let reverse = self.reverse;

        if let Some(err) = state.check_revoked() {
            return RemotePromise {
                promise: Promise::err(err.clone()),
                pipeline: any_pointer::Pipeline::new(Box::new(broken::Pipeline::new(err))),
            };
        }

        let RemotePromise { promise, pipeline } = inner.send();

        let new_pipeline =
            pipeline.map_hook(|hook| Box::new(MembranePipeline::new(hook, state.clone(), reverse)));

        let resp_state = state.clone();
        let new_promise = Promise::from_future(async move {
            race_with_revoked(
                async move {
                    let response = promise.await?;
                    Ok(Response::new(Box::new(MembraneResponse::new(
                        response.into_hook(),
                        resp_state,
                        reverse,
                    ))))
                },
                &state,
            )
            .await
        });

        RemotePromise {
            promise: new_promise,
            pipeline: new_pipeline,
        }
    }

    fn send_streaming(mut self: Box<Self>) -> Promise<(), Error> {
        self.uninstall_transform();
        let inner = self
            .inner
            .take()
            .expect("MembraneRequest inner already taken");
        let state = self.state.clone();

        if let Some(err) = state.check_revoked() {
            return Promise::err(err);
        }

        let promise = inner.send_streaming();
        Promise::from_future(async move { race_with_revoked(promise, &state).await })
    }

    fn tail_send(mut self: Box<Self>) -> Option<(u32, Promise<(), Error>, Box<dyn PipelineHook>)> {
        // Never allow wire-level `takeFromOtherQuestion` shortcuts across a membrane boundary.
        self.uninstall_transform();
        None
    }
}

// =======================================================================================
// ClientHook wrapper

struct MembraneClientInner {
    inner: RefCell<Box<dyn ClientHook>>,
    original_inner_ptr: usize,
    policy: Rc<PolicyState>,
    reverse: bool,
    revoked: Cell<bool>,
    cached_in_wrappers: Cell<bool>,
    resolved: RefCell<Option<Box<dyn ClientHook>>>,
}

impl MembraneClientInner {
    fn remove_from_maps(&self) {
        let self_ptr = self as *const Self as usize;
        self.policy.all_clients.borrow_mut().remove(&self_ptr);
        if self.cached_in_wrappers.replace(false) {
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

    fn apply_revoked(&self, err: Error) {
        if self.revoked.replace(true) {
            return;
        }
        self.remove_from_maps();
        // Drop the replaced inner capability only after releasing the `RefCell` borrow and
        // removing our map entries, in case dropping it re-enters this membrane.
        let old_inner = self.inner.replace(broken::new_cap(err));
        drop(old_inner);
    }

    fn check_revoked(&self) {
        if self.revoked.get() {
            return;
        }
        if let Some(err) = self.policy.check_revoked() {
            self.apply_revoked(err);
        }
    }
}

impl Drop for MembraneClientInner {
    fn drop(&mut self) {
        if !self.revoked.get() {
            self.remove_from_maps();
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
        let (effective_inner, already_revoked) = match policy.check_revoked() {
            Some(err) => (broken::new_cap(err), true),
            None => (inner, false),
        };
        let shared = Rc::new(MembraneClientInner {
            inner: RefCell::new(effective_inner),
            original_inner_ptr,
            policy: policy.clone(),
            reverse,
            revoked: Cell::new(already_revoked),
            cached_in_wrappers: Cell::new(false),
            resolved: RefCell::new(None),
        });
        if !already_revoked {
            let self_ptr = Rc::as_ptr(&shared) as usize;
            policy
                .all_clients
                .borrow_mut()
                .insert(self_ptr, Rc::downgrade(&shared));
        }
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
        let other_resolved = other.resolved.borrow().as_ref().map(|r| r.add_ref());
        if let Some(resolved) = other_resolved {
            return wrap_client_hook(resolved, policy, reverse);
        }
        if other.policy.same_root(policy) && other.reverse != reverse {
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
    let result_hook = if reverse {
        policy.policy.import_external(Client::new(cap), &m)
    } else {
        policy.policy.export_internal(Client::new(cap), &m)
    }
    .into_client_hook();

    // Only cache in `wrappers` / `reverse_wrappers` when `export_internal` / `import_external`
    // returned a live `MembraneClient` for this exact policy, direction, and capability. This
    // avoids bypassing custom wrappers layered over `default_export_internal` /
    // `default_import_external` and avoids inserting freed pointers on revoked membranes.
    if let Some(mc) = (&*result_hook as &dyn Any).downcast_ref::<MembraneClient>() {
        if Rc::ptr_eq(&mc.shared.policy, policy)
            && mc.shared.reverse == reverse
            && mc.shared.original_inner_ptr == cap_ptr
            && !mc.shared.revoked.get()
            && policy.revoked_error.borrow().is_none()
        {
            let wrappers = if reverse {
                &policy.reverse_wrappers
            } else {
                &policy.wrappers
            };
            wrappers
                .borrow_mut()
                .insert(cap_ptr, Rc::downgrade(&mc.shared));
            mc.shared.cached_in_wrappers.set(true);
        }
    }

    result_hook
}

impl MembraneClient {
    fn maybe_defer_before_redirect(&self) -> Option<Box<dyn ClientHook>> {
        if self
            .shared
            .policy
            .policy
            .should_resolve_before_redirecting()
        {
            if let Some(p) = self.when_more_resolved() {
                let keep_alive = self.shared.clone();
                return Some(crate::new_future_client(async move {
                    let _keep_alive = keep_alive;
                    p.await
                }));
            }
        }
        None
    }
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
        let resolved = self.shared.resolved.borrow().as_ref().map(|r| r.add_ref());
        if let Some(resolved) = resolved {
            return resolved.new_call(interface_id, method_id, size_hint);
        }

        self.shared.check_revoked();

        let target = Client::new(self.shared.inner.borrow().add_ref());
        let m = Membrane {
            state: self.shared.policy.clone(),
        };
        let redirect = if self.shared.reverse {
            self.shared
                .policy
                .policy
                .outbound_call(interface_id, method_id, target, &m)
        } else {
            self.shared
                .policy
                .policy
                .inbound_call(interface_id, method_id, target, &m)
        };

        match redirect {
            Err(e) => {
                if let Some(deferred) = self.maybe_defer_before_redirect() {
                    return deferred.new_call(interface_id, method_id, size_hint);
                }
                Request::new(Box::new(broken::Request::new(e, size_hint)))
            }
            Ok(Some(r)) => {
                if let Some(deferred) = self.maybe_defer_before_redirect() {
                    return deferred.new_call(interface_id, method_id, size_hint);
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
        let resolved = self.shared.resolved.borrow().as_ref().map(|r| r.add_ref());
        if let Some(resolved) = resolved {
            return resolved.call(interface_id, method_id, params, results);
        }

        self.shared.check_revoked();

        let target = Client::new(self.shared.inner.borrow().add_ref());
        let m = Membrane {
            state: self.shared.policy.clone(),
        };
        let redirect = if self.shared.reverse {
            self.shared
                .policy
                .policy
                .outbound_call(interface_id, method_id, target, &m)
        } else {
            self.shared
                .policy
                .policy
                .inbound_call(interface_id, method_id, target, &m)
        };

        match redirect {
            Err(e) => {
                if let Some(deferred) = self.maybe_defer_before_redirect() {
                    return deferred.call(interface_id, method_id, params, results);
                }
                Promise::err(e)
            }
            Ok(Some(r)) => {
                if let Some(deferred) = self.maybe_defer_before_redirect() {
                    return deferred.call(interface_id, method_id, params, results);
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
                Promise::from_future(async move { race_with_revoked(promise, &state).await })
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
        let resolved = self.shared.resolved.borrow().as_ref().map(|r| r.add_ref());
        if let Some(resolved) = resolved {
            return Some(resolved);
        }

        self.shared.check_revoked();

        let inner = self.shared.inner.borrow().add_ref();
        let new_inner = inner.get_resolved()?;
        let wrapped = wrap_client_hook(new_inner, &self.shared.policy, self.shared.reverse);
        let result = wrapped.add_ref();
        let old = self.shared.resolved.replace(Some(wrapped));
        drop(old);
        Some(result)
    }

    fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, Error>> {
        let resolved = self.shared.resolved.borrow().as_ref().map(|r| r.add_ref());
        if let Some(resolved) = resolved {
            return Some(Promise::ok(resolved));
        }

        self.shared.check_revoked();

        let inner = self.shared.inner.borrow().add_ref();
        let inner_promise = inner.when_more_resolved()?;
        let shared = self.shared.clone();
        Some(Promise::from_future(async move {
            let new_inner = race_with_revoked(inner_promise, &shared.policy).await?;
            // Re-check `resolved` in case `get_resolved()` or a concurrent
            // `when_more_resolved()` already resolved it while we yielded.
            let existing = shared.resolved.borrow().as_ref().map(|r| r.add_ref());
            if let Some(resolved) = existing {
                return Ok(resolved);
            }
            let wrapped = wrap_client_hook(new_inner, &shared.policy, shared.reverse);
            let result = wrapped.add_ref();
            let old = shared.resolved.replace(Some(wrapped));
            drop(old);
            Ok(result)
        }))
    }

    fn when_resolved(&self) -> Promise<(), Error> {
        crate::rpc::default_when_resolved_impl(self)
    }
}
