//! Structured decision audit emitted by the GDSM step pipeline.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{FillRecord, Leg, MergeRecord, Regime};
use super::MarketSnap;

pub const AUDIT_VERSION: &str = "gdsm-audit-1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AuditCheck {
    pub name: String,
    pub passed: bool,
    pub explanation: String,
    pub observed: Option<String>,
    pub limit: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MarketContext {
    pub condition_id: String,
    pub title: String,
    pub yes_mid: Option<String>,
    pub no_mid: Option<String>,
    pub yes_bid_depth_usd: String,
    pub no_bid_depth_usd: String,
    pub yes_spread: Option<String>,
    pub no_spread: Option<String>,
    pub liquidity_usd: String,
    pub data_ok: bool,
    pub book_ts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct InventorySlice {
    pub yes_shares: String,
    pub no_shares: String,
    pub paired: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CapitalSlice {
    pub equity: String,
    pub available: String,
    pub reserved: String,
    pub invested: String,
    pub realized: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PnlSlice {
    pub realized: String,
    pub unrealized_pair: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StateSlice {
    pub capital: CapitalSlice,
    pub inventory: InventorySlice,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ExecutionAudit {
    pub order_id: Option<String>,
    pub leg: Option<String>,
    pub requested_shares: Option<String>,
    pub executed_shares: Option<String>,
    pub limit_price: Option<String>,
    pub fill_price: Option<String>,
    pub fee: Option<String>,
    pub merge_shares: Option<String>,
    pub merge_pnl: Option<String>,
    pub result: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EventTrigger {
    pub segment_sha: String,
    pub row_index: u32,
    pub ordinal: i64,
    pub kind: String,
    pub token_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DecisionAudit {
    pub seq: u32,
    pub condition_id: String,
    pub action: String,
    pub historical_ts: i64,
    pub regime: String,
    pub market: Option<MarketContext>,
    pub checks: Vec<AuditCheck>,
    pub decision_reason: String,
    pub rejected_alternatives: Vec<String>,
    pub execution: Option<ExecutionAudit>,
    pub state_before: StateSlice,
    pub state_after: StateSlice,
    pub pnl_delta: PnlSlice,
    pub related_fill_id: Option<String>,
    pub related_merge_id: Option<String>,
    pub related_order_id: Option<String>,
}

impl MarketContext {
    pub fn from_snap(snap: &MarketSnap) -> Self {
        Self {
            condition_id: snap.condition_id.clone(),
            title: snap.title.clone(),
            yes_mid: snap.yes.microprice().map(dec_str),
            no_mid: snap.no.microprice().map(dec_str),
            yes_bid_depth_usd: dec_str(snap.yes.bid_depth_usd()),
            no_bid_depth_usd: dec_str(snap.no.bid_depth_usd()),
            yes_spread: snap.yes.spread().map(dec_str),
            no_spread: snap.no.spread().map(dec_str),
            liquidity_usd: dec_str(snap.liquidity_usd),
            data_ok: snap.data_ok,
            book_ts: snap.book_ts,
        }
    }
}

pub fn dec_str(value: Decimal) -> String {
    value.normalize().to_string()
}

pub fn regime_label(regime: Regime) -> String {
    format!("{regime:?}")
}

pub fn leg_label(leg: Leg) -> &'static str {
    match leg {
        Leg::Yes => "YES",
        Leg::No => "NO",
    }
}

pub fn fill_execution(fill: &FillRecord) -> ExecutionAudit {
    ExecutionAudit {
        order_id: Some(fill.order_id.clone()),
        leg: Some(leg_label(fill.leg).into()),
        requested_shares: None,
        executed_shares: Some(dec_str(fill.shares)),
        limit_price: None,
        fill_price: Some(dec_str(fill.price)),
        fee: Some(dec_str(fill.fee)),
        merge_shares: None,
        merge_pnl: None,
        result: format!("{:?}", fill.quality),
    }
}

pub fn merge_execution(merge: &MergeRecord) -> ExecutionAudit {
    ExecutionAudit {
        order_id: None,
        leg: None,
        requested_shares: None,
        executed_shares: None,
        limit_price: None,
        fill_price: None,
        fee: None,
        merge_shares: Some(dec_str(merge.shares)),
        merge_pnl: Some(dec_str(merge.pnl)),
        result: "merged".into(),
    }
}
