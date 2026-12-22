#![cfg(feature = "alloc")]

// `list_list::Builder<T>` accepts a struct type for `T`. The result is a list of
// pointers to structs, but its introspected type is the same as that of a
// `struct_list::Builder<T>`, whose elements are stored inline. Converting between
// the two through `dynamic_value` used to allow out-of-bounds accesses.

use capnp::message::{Builder, HeapAllocator, ReaderOptions};
use capnp::schema_capnp::{capnp_version, node};
use capnp::{dynamic_value, list_list, serialize, struct_list};

#[test]
#[should_panic(expected = "a list_list of structs cannot be converted")]
fn pointer_list_builder_to_dynamic() {
    let mut message = Builder::new(HeapAllocator::new().first_segment_words(2));
    let pointers: list_list::Builder<node::Owned> = message.initn_root(1);
    let structs: struct_list::Builder<node::Owned> =
        dynamic_value::Builder::from(pointers).downcast();
    structs.get(0).set_scope_id(0x4141414141414141);
}

#[test]
#[should_panic(expected = "a list_list of structs cannot be converted")]
fn pointer_list_reader_to_dynamic() {
    let mut message = Builder::new_default();
    let pointers: list_list::Builder<node::Owned> = message.initn_root(1);
    let _ = dynamic_value::Reader::from(pointers.into_reader());
}

#[test]
#[should_panic(expected = "a list_list of structs cannot be converted")]
fn dynamic_to_pointer_list_builder() {
    let mut message = Builder::new_default();
    let mut structs: struct_list::Builder<capnp_version::Owned> = message.initn_root(2);
    // Looks like a far pointer to a landing pad that is out of bounds.
    structs.reborrow().get(1).set_major(2);
    structs.reborrow().get(1).set_micro(8);
    let pointers: list_list::Builder<capnp_version::Owned> =
        dynamic_value::Builder::from(structs).downcast();
    let _ = pointers.get(0);
}

#[test]
#[should_panic(expected = "a list_list of structs cannot be converted")]
fn dynamic_to_pointer_list_reader() {
    let mut message = Builder::new_default();
    message.initn_root::<struct_list::Builder<capnp_version::Owned>>(1);
    let bytes = serialize::write_message_to_words(&message);
    let message = serialize::read_message(&bytes[..], ReaderOptions::new()).unwrap();

    let structs: struct_list::Reader<capnp_version::Owned> = message.get_root().unwrap();
    let pointers: list_list::Reader<capnp_version::Owned> =
        dynamic_value::Reader::from(structs).downcast();
    let _ = pointers.get(0);
}

#[test]
fn nested_pointer_list_as_struct_list() {
    // The outer elements are lists either way, so the conversion is allowed. Getting
    // an inner list follows a pointer, which checks the layout of the target.
    let mut message = Builder::new_default();
    let mut lists: list_list::Builder<list_list::Owned<node::Owned>> = message.initn_root(1);
    lists.reborrow().init(0, 1);
    let lists: list_list::Builder<struct_list::Owned<node::Owned>> =
        dynamic_value::Builder::from(lists).downcast();
    let mut element = lists.get(0).unwrap().get(0);
    element.set_scope_id(0x4141414141414141);
    assert_eq!(element.get_scope_id(), 0x4141414141414141);
}

#[test]
fn debug() {
    let mut message = Builder::new_default();
    let pointers: list_list::Builder<node::Owned> = message.initn_root(3);
    assert_eq!(
        format!("{:?}", pointers.into_reader()),
        "<list of 3 struct pointers>"
    );
}
