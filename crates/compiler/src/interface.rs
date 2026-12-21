//! Port of `Elm.Interface` — what one module exposes to its importers.

use std::collections::{HashMap, HashSet};

use crate::ast::canonical as can;
use crate::ast::source::Associativity;
use crate::data::Name;

/// A custom operator exported by a module (e.g. elm/parser's `|=`).
#[derive(Debug, Clone)]
pub struct BinopDef {
    pub associativity: Associativity,
    pub precedence: u8,
    pub function: Name,
    /// The underlying function's type, filled in after type checking.
    pub tipe: Option<can::Type>,
}

#[derive(Debug, Clone, Default)]
pub struct Interface {
    /// Exported values and their (generalized) types. Types are filled in
    /// after the module is type checked.
    pub values: HashMap<Name, can::Type>,
    /// Exported value names (known before type checking).
    pub value_names: HashSet<Name>,
    /// Exported union types.
    pub unions: HashMap<Name, can::Union>,
    /// Unions exported with `(..)` — their constructors are visible.
    pub open_unions: HashSet<Name>,
    /// Exported type aliases: name -> (vars, canonical body).
    pub aliases: HashMap<Name, (Vec<Name>, can::Type)>,
    /// Exported custom operators.
    pub binops: HashMap<Name, BinopDef>,
}

/// The interfaces a module is compiled against, by module name.
///
/// A module is handed the interface of everything it can reach through its
/// imports, and looks at very few of them: the ones it imports itself, and
/// whichever others the types it touches come from. In a build an interface
/// arrives encoded (it crossed a thread, or came out of the cache), so each
/// one is decoded the first time somebody asks for it and not before. An
/// application's entry module can reach all three hundred and sixty others,
/// and decoding every one of them used to cost several times what compiling
/// the module did.
#[derive(Default)]
pub struct Interfaces {
    slots: HashMap<Name, Slot>,
    /// An encoded interface would not decode.
    broken: std::cell::Cell<bool>,
}

struct Slot {
    interface: std::cell::OnceCell<Option<Interface>>,
    /// Empty for an interface that was put in decoded.
    encoded: Option<std::sync::Arc<Vec<u8>>>,
}

impl Interfaces {
    pub fn new() -> Interfaces {
        Interfaces::default()
    }

    pub fn with_capacity(capacity: usize) -> Interfaces {
        Interfaces { slots: HashMap::with_capacity(capacity), broken: Default::default() }
    }

    pub fn insert(&mut self, name: Name, interface: Interface) {
        self.slots.insert(name, Slot { interface: Some(interface).into(), encoded: None });
    }

    /// An interface as `cache::encode_interface` wrote it, to be decoded if
    /// it is ever looked at.
    pub fn insert_encoded(&mut self, name: Name, encoded: std::sync::Arc<Vec<u8>>) {
        self.slots.insert(name, Slot { interface: Default::default(), encoded: Some(encoded) });
    }

    pub fn get(&self, name: &Name) -> Option<&Interface> {
        let slot = self.slots.get(name)?;
        let interface = slot.interface.get_or_init(|| {
            let decoded = slot.encoded.as_ref().and_then(|bytes| crate::cache::decode_interface(bytes));
            if decoded.is_none() {
                self.broken.set(true);
            }
            decoded
        });
        interface.as_ref()
    }

    /// Take `name` out, if it has been decoded: what there is to keep of it.
    pub fn take_decoded(&mut self, name: &Name) -> Option<Interface> {
        self.slots.remove(name)?.interface.into_inner().flatten()
    }

    /// Whether some interface that was asked for would not decode. Whatever
    /// was concluded without it is not to be trusted.
    pub fn is_broken(&self) -> bool {
        self.broken.get()
    }

    /// Every interface, decoding whichever have not been.
    pub fn iter(&self) -> impl Iterator<Item = (&Name, &Interface)> {
        self.slots.keys().filter_map(|name| Some((name, self.get(name)?)))
    }
}
