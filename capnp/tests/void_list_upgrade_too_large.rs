#![cfg(feature = "alloc")]

use capnp::message::Builder;
use capnp::schema_capnp::field;
use capnp::{any_pointer, primitive_list, struct_list};

/// A list of Void takes up no space, no matter how many elements it has.
/// Upgrading one to a struct list must allocate space for the structs. If that
/// would be too much space, we should get an error, not a panic.
#[test]
fn void_list_upgrade_too_large() {
    let mut message = Builder::new_default();
    {
        let root: any_pointer::Builder = message.init_root();
        root.initn_as::<primitive_list::Builder<()>>(1 << 27);
    }
    let root: any_pointer::Builder = message.get_root().unwrap();
    // `Field` is 7 words, and 7 * 2^27 > 2^29.
    let result = root.get_as::<struct_list::Builder<field::Owned>>();
    assert!(matches!(
        result.map(|l| l.len()),
        Err(capnp::Error {
            kind: capnp::ErrorKind::MessageTooLarge(_),
            ..
        })
    ));
}

/// A small list of Void can still be upgraded.
#[test]
fn void_list_upgrade() {
    let mut message = Builder::new_default();
    {
        let root: any_pointer::Builder = message.init_root();
        root.initn_as::<primitive_list::Builder<()>>(3);
    }
    let root: any_pointer::Builder = message.get_root().unwrap();
    let mut list = root.get_as::<struct_list::Builder<field::Owned>>().unwrap();
    assert_eq!(list.len(), 3);
    list.reborrow().get(2).set_name("two");
    assert_eq!(list.into_reader().get(2).get_name().unwrap(), "two");
}
