#![cfg(feature = "alloc")]

use capnp::capability::{Promise, Request};
use capnp::message::Builder;
use capnp::private::capability::{ClientHook, ParamsHook, ResultsHook};
use capnp::private::layout::CapTable;
use capnp::traits::ImbueMut;
use capnp::{any_pointer, any_pointer_list, text};
use std::rc::Rc;

/// A capability whose liveness can be observed through the strong count of its `Rc`.
struct DummyHook(Rc<()>);

impl DummyHook {
    fn create() -> (Box<dyn ClientHook>, Rc<()>) {
        let rc = Rc::new(());
        (Box::new(Self(rc.clone())), rc)
    }
}

impl ClientHook for DummyHook {
    fn add_ref(&self) -> Box<dyn ClientHook> {
        Box::new(Self(self.0.clone()))
    }
    fn new_call(
        &self,
        _interface_id: u64,
        _method_id: u16,
        _size_hint: Option<capnp::MessageSize>,
    ) -> Request<any_pointer::Owned, any_pointer::Owned> {
        unimplemented!()
    }
    fn call(
        &self,
        _interface_id: u64,
        _method_id: u16,
        _params: Box<dyn ParamsHook>,
        _results: Box<dyn ResultsHook>,
    ) -> Promise<(), capnp::Error> {
        unimplemented!()
    }
    fn get_brand(&self) -> usize {
        0
    }
    fn get_ptr(&self) -> usize {
        0
    }
    fn get_resolved(&self) -> Option<Box<dyn ClientHook>> {
        None
    }
    fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, capnp::Error>> {
        None
    }
    fn when_resolved(&self) -> Promise<(), capnp::Error> {
        unimplemented!()
    }
}

/// Clearing a pointer that holds a capability used to panic.
#[test]
fn clear_capability_pointer() {
    let mut message = Builder::new_default();
    let mut caps = CapTable::new();
    let mut root: any_pointer::Builder = message.init_root();
    root.imbue_mut(&mut caps);
    let (hook, alive) = DummyHook::create();
    root.set_as_capability(hook);
    assert!(!root.is_null());
    assert_eq!(Rc::strong_count(&alive), 2);
    root.clear();
    assert!(root.is_null());

    // The capability got released, and its slot in the table is now empty.
    assert_eq!(Rc::strong_count(&alive), 1);
    assert_eq!(caps.len(), 1);
    assert!(caps[0].is_none());
}

/// Overwriting a pointer that holds a capability used to panic.
#[test]
fn overwrite_capability_pointer_with_text() {
    let mut message = Builder::new_default();
    let mut caps = CapTable::new();
    let mut root: any_pointer::Builder = message.init_root();
    root.imbue_mut(&mut caps);
    let (hook, alive) = DummyHook::create();
    root.set_as_capability(hook);
    root.set_as::<text::Owned>("hello").unwrap();
    assert_eq!(Rc::strong_count(&alive), 1);
    assert_eq!(root.get_as::<text::Builder>().unwrap(), "hello");
}

/// Overwriting a capability with another capability releases the first one
/// and leaves the second one in place.
#[test]
fn overwrite_capability_pointer_with_capability() {
    let mut message = Builder::new_default();
    let mut caps = CapTable::new();
    let mut root: any_pointer::Builder = message.init_root();
    root.imbue_mut(&mut caps);
    let (hook1, alive1) = DummyHook::create();
    let (hook2, alive2) = DummyHook::create();
    root.set_as_capability(hook1);
    root.set_as_capability(hook2);
    assert_eq!(Rc::strong_count(&alive1), 1);
    assert_eq!(Rc::strong_count(&alive2), 2);

    assert_eq!(caps.len(), 2);
    assert!(caps[0].is_none());
    assert!(caps[1].is_some());
}

/// Overwriting a struct or list pointer with a capability used to leave the
/// old object in place, unzeroed.
#[test]
fn overwrite_text_pointer_with_capability() {
    let mut message = Builder::new_default();
    let mut caps = CapTable::new();
    {
        let mut root: any_pointer::Builder = message.init_root();
        root.imbue_mut(&mut caps);
        root.set_as::<text::Owned>("hello").unwrap();
        let (hook, _alive) = DummyHook::create();
        root.set_as_capability(hook);
    }
    let segments = message.get_segments_for_output();
    assert_eq!(segments.len(), 1);
    // Everything after the root pointer got zeroed.
    assert!(segments[0][8..].iter().all(|&b| b == 0));
}

/// Capabilities nested inside of an object get released when the pointer
/// to that object is cleared.
#[test]
fn clear_pointer_to_list_of_capabilities() {
    let mut message = Builder::new_default();
    let mut caps = CapTable::new();
    let mut root: any_pointer::Builder = message.init_root();
    root.imbue_mut(&mut caps);
    let (hook0, alive0) = DummyHook::create();
    let (hook1, alive1) = DummyHook::create();
    {
        let mut list = root.reborrow().initn_as::<any_pointer_list::Builder>(2);
        list.reborrow().get(0).set_as_capability(hook0);
        list.reborrow().get(1).set_as_capability(hook1);
    }
    assert_eq!(Rc::strong_count(&alive0), 2);
    assert_eq!(Rc::strong_count(&alive1), 2);
    root.clear();
    assert_eq!(Rc::strong_count(&alive0), 1);
    assert_eq!(Rc::strong_count(&alive1), 1);
}

/// Copying a null pointer from another message over a capability releases it.
#[test]
fn overwrite_capability_pointer_with_null_from_message() {
    let mut other = Builder::new_default();
    other.init_root::<any_pointer::Builder>();
    let null: any_pointer::Reader = other.get_root_as_reader().unwrap();
    assert!(null.is_null());

    let mut message = Builder::new_default();
    let mut caps = CapTable::new();
    let mut root: any_pointer::Builder = message.init_root();
    root.imbue_mut(&mut caps);
    let (hook, alive) = DummyHook::create();
    root.set_as_capability(hook);
    root.set_as::<any_pointer::Owned>(null).unwrap();
    assert!(root.is_null());
    assert_eq!(Rc::strong_count(&alive), 1);
}

/// Copying a null pointer from another message over a struct or list pointer
/// zeroes the old object.
#[test]
fn overwrite_text_pointer_with_null_from_message() {
    let mut other = Builder::new_default();
    other.init_root::<any_pointer::Builder>();
    let null: any_pointer::Reader = other.get_root_as_reader().unwrap();

    let mut message = Builder::new_default();
    {
        let mut root: any_pointer::Builder = message.init_root();
        root.set_as::<text::Owned>("hello").unwrap();
        root.set_as::<any_pointer::Owned>(null).unwrap();
    }
    let segments = message.get_segments_for_output();
    assert_eq!(segments.len(), 1);
    assert!(segments[0].iter().all(|&b| b == 0));
}
