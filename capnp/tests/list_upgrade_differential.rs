#![cfg(feature = "alloc")]

//! Lists can be accessed as types other than the one they were written as, to
//! support schema evolution. For example, a struct list can be accessed as a
//! list of pointers or as a list of primitives. This test writes lists of many
//! types, accesses each as many types, and checks that the various ways of
//! accessing a list agree with each other.

use capnp::message::{Builder, HeapAllocator};
use capnp::private::layout::PrimitiveElement;
use capnp::schema_capnp::{capnp_version, field, node, superclass};
use capnp::traits::OwnedStruct;
use capnp::{any_pointer, primitive_list, struct_list, text_list};
use std::fmt::Debug;

type Msg = Builder<HeapAllocator>;
type Vals = Result<Vec<String>, String>;

fn dbg_str<T: Debug>(x: &T) -> String {
    format!("{x:?}")
}

/// Both must succeed with the same values, or both must fail.
fn compare(name: &str, what: &str, x: &Vals, y: &Vals) {
    match (x, y) {
        (Ok(a), Ok(b)) => assert_eq!(a, b, "{name}: {what}"),
        (Err(_), Err(_)) => (),
        _ => panic!("{name}: {what}: {x:?} vs {y:?}"),
    }
}

fn copy_of<T: capnp::traits::Owned>(r: impl capnp::traits::SetterInput<T>) -> Msg {
    let mut m = Builder::new_default();
    m.set_root(r).unwrap();
    m
}

/// `a`: values seen by a reader, before any builder has touched the list.
/// `b`: values seen by a builder.
/// `c`: values seen by a reader made from that builder with `into_reader()`.
/// `d`: values seen by a reader of a copy of `c`.
/// `a2`: values seen by a fresh reader, after the builder has touched the list.
///
/// We do not compare `a` to `b`, because they can legitimately differ: a builder
/// for a struct list upgrades the list in place, which can make visible some
/// fields that a reader of the original list had to treat as absent.
fn finish(name: &str, _a: Vals, b: Vals, c: Vals, d: Vals, a2: Vals) {
    compare(name, "builder vs into_reader", &b, &c);
    compare(name, "into_reader vs copy", &c, &d);
    compare(name, "builder vs reader afterwards", &b, &a2);
}

fn check_prim<T>(name: &str, make: &dyn Fn() -> Msg)
where
    T: PrimitiveElement + Copy + Debug + capnp::introspect::Introspect + 'static,
{
    let name = format!("{name} as {}", std::any::type_name::<T>());
    let mut m = make();
    let rd = |m: &Msg| -> Vals {
        let l: primitive_list::Reader<T> = m.get_root_as_reader().map_err(|e| e.to_string())?;
        Ok(l.iter().map(|x| dbg_str(&x)).collect())
    };
    let a = rd(&m);
    let (b, c, d) = match m.get_root::<primitive_list::Builder<T>>() {
        Ok(l) => {
            let b: Vals = Ok((0..l.len()).map(|i| dbg_str(&l.get(i))).collect());
            let r = l.into_reader();
            let c: Vals = Ok(r.iter().map(|x| dbg_str(&x)).collect());
            let m2 = copy_of::<primitive_list::Owned<T>>(r);
            (b, c, rd(&m2))
        }
        Err(e) => (Err(e.to_string()), Err(e.to_string()), Err(e.to_string())),
    };
    let a2 = rd(&m);
    finish(&name, a, b, c, d, a2);
}

fn check_text(name: &str, make: &dyn Fn() -> Msg) {
    let name = format!("{name} as text");
    let mut m = make();
    let all = |l: text_list::Reader| -> Vec<String> {
        l.iter().map(|x| dbg_str(&x.map_err(|_| ()))).collect()
    };
    let rd = |m: &Msg| -> Vals { Ok(all(m.get_root_as_reader().map_err(|e| e.to_string())?)) };
    let a = rd(&m);
    let (b, c, d) = match m.get_root::<text_list::Builder>() {
        Ok(mut l) => {
            let b: Vals = Ok((0..l.len())
                .map(|i| dbg_str(&l.reborrow().get(i).map(|t| t.into_reader()).map_err(|_| ())))
                .collect());
            let r = l.into_reader();
            let m2 = copy_of::<text_list::Owned>(r);
            (b, Ok(all(r)), rd(&m2))
        }
        Err(e) => (Err(e.to_string()), Err(e.to_string()), Err(e.to_string())),
    };
    let a2 = rd(&m);
    finish(&name, a, b, c, d, a2);
}

fn check_struct<S: OwnedStruct>(name: &str, make: &dyn Fn() -> Msg)
where
    for<'a> S::Reader<'a>: Debug,
    for<'a> S::Builder<'a>: Into<capnp::dynamic_value::Builder<'a>>,
{
    let name = format!("{name} as struct {}", std::any::type_name::<S>());
    let mut m = make();
    let all =
        |l: struct_list::Reader<S>| -> Vec<String> { l.iter().map(|x| dbg_str(&x)).collect() };
    let rd = |m: &Msg| -> Vals { Ok(all(m.get_root_as_reader().map_err(|e| e.to_string())?)) };
    let a = rd(&m);
    let (b, c, d) = match m.get_root::<struct_list::Builder<S>>() {
        Ok(mut l) => {
            let b: Vals = Ok((0..l.len())
                .map(|i| {
                    let dv: capnp::dynamic_value::Builder = l.reborrow().get(i).into();
                    let ds: capnp::dynamic_struct::Builder = dv.downcast();
                    let s = ds.reborrow_as_reader();
                    dbg_str(&s)
                })
                .collect());
            let r = l.into_reader();
            let m2 = copy_of::<struct_list::Owned<S>>(r);
            (b, Ok(all(r)), rd(&m2))
        }
        Err(e) => (Err(e.to_string()), Err(e.to_string()), Err(e.to_string())),
    };
    let a2 = rd(&m);
    finish(&name, a, b, c, d, a2);
}

/// The full matrix takes a long time under Miri, so there we only run enough of
/// it to cover each kind of in-place upgrade: from a void list, from a primitive
/// list, from a pointer list, and from struct lists that lack a data section or
/// a pointer section.
const MIRI_SOURCES: &[&str] = &["void", "u8", "text", "capnp_version", "parameter"];

fn check_all(name: &str, make: &dyn Fn() -> Msg) {
    if cfg!(miri) {
        if MIRI_SOURCES.contains(&name) {
            check_prim::<()>(name, make);
            check_prim::<u8>(name, make);
            check_text(name, make);
            check_struct::<superclass::Owned>(name, make);
        }
        return;
    }
    check_prim::<()>(name, make);
    check_prim::<bool>(name, make);
    check_prim::<u8>(name, make);
    check_prim::<u16>(name, make);
    check_prim::<u32>(name, make);
    check_prim::<u64>(name, make);
    check_prim::<f64>(name, make);
    check_text(name, make);
    check_struct::<capnp_version::Owned>(name, make); // 1 data, 0 ptrs
    check_struct::<node::parameter::Owned>(name, make); // 0 data, 1 ptr
    check_struct::<superclass::Owned>(name, make); // 1 data, 1 ptr
    check_struct::<field::Owned>(name, make); // 3 data, 4 ptrs
}

const N: u32 = 3;

fn prim<T>(vals: [T; 3]) -> impl Fn() -> Msg
where
    T: PrimitiveElement + Copy + capnp::introspect::Introspect + 'static,
{
    move || {
        let mut m = Builder::new_default();
        {
            let root: any_pointer::Builder = m.init_root();
            let mut l = root.initn_as::<primitive_list::Builder<T>>(N);
            for i in 0..N {
                l.set(i, vals[i as usize]);
            }
        }
        m
    }
}

#[test]
fn differential() {
    check_all("void", &prim([(), (), ()]));
    check_all("bool", &prim([true, false, true]));
    check_all("u8", &prim([0x81u8, 0x7f, 0x03]));
    check_all("u16", &prim([0x8101u16, 0x7fff, 0x0305]));
    check_all("u32", &prim([0x8101_a0b1u32, 0x7fff_ffff, 0x0305_0709]));
    check_all(
        "u64",
        &prim([0x8101_a0b1_c2d3_e4f5u64, u64::MAX, 0x0305_0709_0b0d_0f11]),
    );
    check_all("text", &|| {
        let mut m = Builder::new_default();
        {
            let root: any_pointer::Builder = m.init_root();
            let mut l = root.initn_as::<text_list::Builder>(N);
            l.set(0, "zero");
            l.set(2, "two");
        }
        m
    });
    check_all("capnp_version", &|| {
        let mut m = Builder::new_default();
        {
            let root: any_pointer::Builder = m.init_root();
            let mut l = root.initn_as::<struct_list::Builder<capnp_version::Owned>>(N);
            for i in 0..N {
                let mut e = l.reborrow().get(i);
                e.set_major(0x8101 + i as u16);
                e.set_minor(0x91 + i as u8);
                e.set_micro(0xa1 + i as u8);
            }
        }
        m
    });
    check_all("parameter", &|| {
        let mut m = Builder::new_default();
        {
            let root: any_pointer::Builder = m.init_root();
            let mut l = root.initn_as::<struct_list::Builder<node::parameter::Owned>>(N);
            l.reborrow().get(0).set_name("p0");
            l.reborrow().get(2).set_name("p2");
        }
        m
    });
    check_all("superclass", &|| {
        let mut m = Builder::new_default();
        {
            let root: any_pointer::Builder = m.init_root();
            let mut l = root.initn_as::<struct_list::Builder<superclass::Owned>>(N);
            for i in 0..N {
                let mut e = l.reborrow().get(i);
                e.set_id(0x8101_a0b1_c2d3_e4f5 + u64::from(i));
                e.init_brand().init_scopes(i);
            }
        }
        m
    });
    check_all("field", &|| {
        let mut m = Builder::new_default();
        {
            let root: any_pointer::Builder = m.init_root();
            let mut l = root.initn_as::<struct_list::Builder<field::Owned>>(N);
            for i in 0..N {
                let mut e = l.reborrow().get(i);
                e.set_name(format!("f{i}"));
                e.set_code_order(0x8101 + i as u16);
                e.set_discriminant_value(7);
                e.init_annotations(i);
            }
        }
        m
    });
}
