#![cfg(feature = "alloc")]

use capnp::message::Builder;
use capnp::schema_capnp::field;
use capnp::{any_pointer, dynamic_list, dynamic_struct, dynamic_value, list_list, struct_list};

/// Getting an element of a dynamic `List(List(SomeStruct))` builder used to panic.
#[test]
fn dynamic_list_of_struct_lists_builder_get() {
    let mut message = Builder::new_default();
    let root: any_pointer::Builder = message.init_root();
    let mut ll = root.initn_as::<list_list::Builder<struct_list::Owned<field::Owned>>>(1);
    ll.reborrow().init(0, 2).get(1).set_name("one");

    let outer: dynamic_list::Builder = dynamic_value::Builder::from(ll).downcast();
    let inner: dynamic_list::Builder = outer.get(0).unwrap().downcast();
    assert_eq!(inner.len(), 2);
    let element: dynamic_struct::Builder = inner.get(1).unwrap().downcast();
    let name: capnp::text::Builder = element.get_named("name").unwrap().downcast();
    assert_eq!(name, "one");
}
