//! Core domain types that flow through the pipeline
//! (spec §11, §12): `NewsEvent` → `Quote` → `RuleDecision` → `Order` →
//! `Position`.
//!
//! `mod.rs` only declares and re-exports; every type lives in its own file, as
//! prescribed by spec §11. `symbol.rs` is the one addition: `Symbol` is shared
//! by every other model type, so giving it a file keeps the others pure.

pub mod decision;
pub mod event;
pub mod instrument;
pub mod intern;
pub mod order;
pub mod position;
pub mod quote;
pub mod symbol;

pub use decision::RuleDecision;
pub use event::{NewsCategory, NewsEvent, Sentiment};
pub use instrument::{
    CorporateActionState, IdentityError, InstrumentId, InstrumentIdentity, InstrumentRegistry,
    InstrumentType, Isin,
};
pub use intern::{SymbolEntry, SymbolId, SymbolTable};
pub use order::{Order, OrderAck, OrderSide, OrderStatus, OrderType};
pub use position::Position;
pub use quote::{Quote, Trade};
pub use symbol::{KNOWN_SYMBOLS, Symbol, UnknownSymbol};
