pub mod codec;
pub mod http;
pub mod jsonrpc;
pub mod mosv_view;
pub mod schema;
pub mod server;
pub mod views;

include!(concat!(env!("OUT_DIR"), "/build_label.rs"));

pub use jsonrpc::{
    ClientFetchWire, ClientOverviewSource, ClientUpgradeWire, parse_fetch_page_wire,
    parse_overview_source_wire, parse_upgrade_wire,
};
pub use mosv_view::render_offline_value;
pub use server::{AdminConfig, ProtocolServer, UpgradeSync};
