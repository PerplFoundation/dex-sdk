use alloy::primitives::{B256, I256, U256};
use fastnum::{D64, D256, UD64, UD128};

use super::*;
use crate::{abi::dex::Exchange::PerpetualInfoV2, types};

const FUNDING_RATE_SCALE: u8 = 5;
const LEVERAGE_SCALE: u8 = 2;

/// The block of the first funding event strictly after `block`.
///
/// Funding events fall on one exchange-wide grid of multiples of
/// `funding_interval`, shared by every contract. A contract activated
/// part-way through an interval therefore anchors to the *next* grid block,
/// not to the block on which it was activated.
///
/// The boundary case is deliberate: a `block` already on the grid advances a
/// full interval, because the event at that block belongs to the schedule
/// that was already running when the contract was activated.
///
/// A zero `funding_interval` has no grid to round onto; the block is returned
/// unchanged rather than dividing by zero, so that a malformed exchange
/// configuration degrades instead of panicking inside an event reducer.
fn next_funding_event_block(block: u64, funding_interval: u64) -> u64 {
    if funding_interval == 0 {
        return block;
    }
    block - (block % funding_interval) + funding_interval
}

/// Operating status of a perpetual contract.
///
/// The exchange's `PerpStatusEnum`, plus the two states it has no value for:
/// a contract it has removed, and a value this SDK revision does not know.
/// Only [`Self::Operational`] accepts orders and position changes; see
/// [`Self::is_operational`]. The exchange reports no event for the status
/// itself, so it is derived from the pause and unwind events that move it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PerpetualStatus {
    /// Closed for trading: only cancellations go through; new orders,
    /// collateral changes, liquidations and deleveraging are refused. Mark
    /// price and funding keep updating. May reopen, or proceed into an
    /// unwind.
    Paused,
    /// Unwind (delisting) stage 1: paused, and the mark price and funding
    /// updates stop as well, so the settlement value of every position can be
    /// computed from a stable state. Can no longer reopen directly; can still
    /// be cleared back to [`Self::Paused`].
    UnwindPrepared,
    /// Unwind stage 2: the total settlement value is committed and the mark
    /// price is final; positions are about to be paid out pro rata at it. Can
    /// still be cleared back to [`Self::UnwindPrepared`].
    UnwindInitialized,
    /// Unwind stage 3: positions are being paid out and removed. Irreversible;
    /// ends in [`Self::Paused`] with no positions left (orders stay on the
    /// book until cancelled).
    UnwindStarted,
    /// Accepts orders and position changes.
    Operational,
    /// Removed from the exchange: its on-chain state is gone. The SDK keeps
    /// the contract so a reference to it still answers, but nothing about it
    /// changes any more.
    Removed,
    /// A status value this SDK revision does not know, carried as reported.
    /// Never tradeable: the contract's rules for it are unknown.
    Unknown(u8),
}

impl PerpetualStatus {
    /// The status the exchange reports as a raw `PerpStatusEnum` value.
    pub fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::Paused,
            1 => Self::UnwindPrepared,
            2 => Self::UnwindInitialized,
            3 => Self::UnwindStarted,
            4 => Self::Operational,
            other => Self::Unknown(other),
        }
    }

    /// Whether the contract accepts orders and position changes. Anything
    /// else - paused, unwinding, removed or unknown - refuses them, and the
    /// [`crate::types::OrderRequestBuilder`] refuses to build them.
    pub fn is_operational(self) -> bool { self == Self::Operational }

    /// Whether the contract is in the unwind process, in any of its stages.
    pub fn is_unwinding(self) -> bool {
        matches!(self, Self::UnwindPrepared | Self::UnwindInitialized | Self::UnwindStarted)
    }
}

impl std::fmt::Display for PerpetualStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Paused => write!(f, "paused"),
            Self::UnwindPrepared => write!(f, "unwind prepared"),
            Self::UnwindInitialized => write!(f, "unwind initialized"),
            Self::UnwindStarted => write!(f, "unwind started"),
            Self::Operational => write!(f, "operational"),
            Self::Removed => write!(f, "removed"),
            Self::Unknown(raw) => write!(f, "unknown status {raw}"),
        }
    }
}

/// Perpetual contract tradeable at the exchange.
///
/// Provides the current state of contract parameters, market data and
/// order book.
#[derive(Clone, derive_more::Debug)]
pub struct Perpetual {
    instant: types::StateInstant,
    state_instant: types::StateInstant,
    id: types::PerpetualId,
    name: String,
    symbol: String,
    status: PerpetualStatus,

    price_converter: num::Converter,
    size_converter: num::Converter,
    leverage_converter: num::Converter,
    fee_converter: num::Converter,
    funding_rate_converter: num::Converter,
    funding_sum_converter: num::Converter,
    #[debug("{base_price}")]
    base_price: UD64, // SC allocates 32 bits

    fee_schedule: FeeSchedule,
    #[debug("{initial_margin}")]
    initial_margin: UD64, // SC allocates 16 bits
    #[debug("{maintenance_margin}")]
    maintenance_margin: UD64, // SC allocates 16 bits

    #[debug("{last_price}")]
    last_price: UD64, // SC allocates 32 bits
    last_price_block: Option<u64>,
    last_price_timestamp: u64,

    #[debug("{mark_price}")]
    mark_price: UD64, // SC allocates 32 bits
    mark_price_block: Option<u64>,
    mark_price_timestamp: u64,

    #[debug("{oracle_price}")]
    oracle_price: UD64, // SC allocates 32 bits
    oracle_price_block: Option<u64>,
    oracle_price_timestamp: u64,

    #[debug("{prev_funding_rate}")]
    prev_funding_rate: D64, // SC allocates 16 bits of precision
    #[debug("{:?}", next_funding_rate.map(|v| format!("{v}")))]
    next_funding_rate: Option<D64>, // SC allocates 16 bits of precision
    #[debug("{:?}", next_funding_payment.map(|v| format!("{v}")))]
    next_funding_payment: Option<D256>, // SC allocates 48 bits of precision
    next_funding_event_block: Option<u64>,
    funding_start_block: u64,

    oracle_feed_id: B256,
    is_oracle_used: bool,
    price_max_age_sec: u64,

    l3_book: OrderBook,

    #[debug("{open_interest}")]
    open_interest: UD128,
}

impl Perpetual {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        instant: types::StateInstant,
        id: types::PerpetualId,
        info: &PerpetualInfoV2,
        fee_schedule: FeeSchedule,
        initial_margin: U256,
        maintenance_margin: U256,
    ) -> Self {
        let price_converter = num::Converter::new(info.priceDecimals.to());
        let size_converter = num::Converter::new(info.lotDecimals.to());
        let leverage_converter = num::Converter::new(LEVERAGE_SCALE);
        let fee_converter = num::fee_converter();
        let funding_rate_converter = num::Converter::new(FUNDING_RATE_SCALE);
        // Funding sum converter applies to PNS funding payments/sums, combines scaling
        // exponent and price decimals
        let funding_sum_converter = num::Converter::new(
            info.fundingSumScalingExp.to::<u8>() + info.priceDecimals.to::<u8>(),
        );
        Self {
            instant,
            state_instant: instant,
            id,
            name: info.name.clone(),
            symbol: info.symbol.clone(),
            status: PerpetualStatus::from_raw(info.status),

            price_converter,
            size_converter,
            leverage_converter,
            fee_converter,
            funding_rate_converter,
            funding_sum_converter,
            base_price: price_converter.from_unsigned(info.basePricePNS),

            fee_schedule,
            // Margins are in hundredths
            initial_margin: leverage_converter.from_unsigned(initial_margin),
            // Margins are in hundredths
            maintenance_margin: leverage_converter.from_unsigned(maintenance_margin),

            last_price: price_converter.from_unsigned(info.lastPNS),
            last_price_block: None,
            last_price_timestamp: info.lastTimestamp.to(),

            mark_price: price_converter.from_unsigned(info.markPNS),
            mark_price_block: None,
            mark_price_timestamp: info.markTimestamp.to(),

            oracle_price: price_converter.from_unsigned(info.oraclePNS),
            oracle_price_block: None,
            oracle_price_timestamp: info.oracleTimestampSec.to(),

            prev_funding_rate: funding_rate_converter
                .from_signed(I256::try_from(info.fundingRatePct100k).unwrap()),
            next_funding_rate: None,
            next_funding_payment: None,
            next_funding_event_block: None,
            funding_start_block: info.fundingStartBlock.to(),

            oracle_feed_id: info.linkFeedId,
            is_oracle_used: !info.ignOracle,
            price_max_age_sec: info.refPriceMaxAgeSec.to(),

            l3_book: OrderBook::new(),

            open_interest: size_converter.from_unsigned(info.longOpenInterestLNS),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn added(
        instant: types::StateInstant,
        id: types::PerpetualId,
        name: String,
        symbol: String,
        status: PerpetualStatus,
        price_decimals: u8,
        size_decimals: u8,
        base_price: U256,
        fee_schedule: FeeSchedule,
        initial_margin: U256,
        maintenance_margin: U256,
    ) -> Self {
        let price_converter = num::Converter::new(price_decimals);
        let size_converter = num::Converter::new(size_decimals);
        let leverage_converter = num::Converter::new(LEVERAGE_SCALE);
        let fee_converter = num::fee_converter();
        let funding_rate_converter = num::Converter::new(FUNDING_RATE_SCALE);
        // Funding sum scaling exp is configured separately via
        // `setFundingSumScalingExp` and starts at 0 until that event arrives
        let funding_sum_converter = num::Converter::new(price_decimals);
        Self {
            instant,
            state_instant: instant,
            id,
            name,
            symbol,
            status,

            price_converter,
            size_converter,
            leverage_converter,
            fee_converter,
            funding_rate_converter,
            funding_sum_converter,
            base_price: price_converter.from_unsigned(base_price),

            fee_schedule,
            // Margins are in hundredths
            initial_margin: leverage_converter.from_unsigned(initial_margin),
            // Margins are in hundredths
            maintenance_margin: leverage_converter.from_unsigned(maintenance_margin),

            last_price: UD64::ZERO,
            last_price_block: None,
            last_price_timestamp: 0,

            mark_price: UD64::ZERO,
            mark_price_block: None,
            mark_price_timestamp: 0,

            oracle_price: UD64::ZERO,
            oracle_price_block: None,
            oracle_price_timestamp: 0,

            prev_funding_rate: D64::ZERO,
            next_funding_rate: None,
            next_funding_payment: None,
            next_funding_event_block: None,
            funding_start_block: 0,

            oracle_feed_id: B256::ZERO,
            is_oracle_used: true,
            price_max_age_sec: 60,

            l3_book: OrderBook::new(),

            open_interest: UD128::ZERO,
        }
    }

    /// Instant the perpetual contract state is consistent with or was last
    /// updated at.
    pub fn instant(&self) -> types::StateInstant { self.instant }

    /// ID of the perpetual contract.
    pub fn id(&self) -> types::PerpetualId { self.id }

    /// Name of the perpetual contract.
    pub fn name(&self) -> String { self.name.clone() }

    /// Symbol of the perpetual contract.
    pub fn symbol(&self) -> String { self.symbol.clone() }

    /// Operating status of the perpetual contract.
    pub fn status(&self) -> PerpetualStatus { self.status }

    /// Whether the contract accepts orders and position changes. False while
    /// paused, in any unwind stage, once removed, and for a status this SDK
    /// does not know.
    pub fn is_operational(&self) -> bool { self.status.is_operational() }

    /// Whether the contract is merely paused: closed for trading, but neither
    /// being unwound nor removed. Use [`Self::is_operational`] to decide
    /// whether an order can go on - this is false in every unwind stage too.
    pub fn is_paused(&self) -> bool { self.status == PerpetualStatus::Paused }

    /// Converter of prices between internal fixed-point and decimal
    /// representations.
    pub fn price_converter(&self) -> num::Converter { self.price_converter }

    /// Converter of sizes between internal fixed-point and decimal
    /// representations.
    pub fn size_converter(&self) -> num::Converter { self.size_converter }

    /// Converter of leverage/margin between internal fixed-point and decimal
    /// representations.
    pub fn leverage_converter(&self) -> num::Converter { self.leverage_converter }

    /// Converter of fees between internal fixed-point and decimal
    /// representations.
    pub fn fee_converter(&self) -> num::Converter { self.fee_converter }

    /// Converter of funding rates between internal fixed-point and decimal
    /// representations.
    pub fn funding_rate_converter(&self) -> num::Converter { self.funding_rate_converter }

    /// Converter for funding sums / per-unit funding payments.
    /// Scales by `10^(fundingSumScalingExp + priceDecimals)` as funding
    /// sums/payments are originaly in price numeric system.
    pub fn funding_sum_converter(&self) -> num::Converter { self.funding_sum_converter }

    /// Fee schedule the contract resolves its fees from: a `(taker, maker)` fee
    /// pair per account fee tier, plus the key identifying whether the schedule
    /// is shared with other contracts.
    pub fn fee_schedule(&self) -> FeeSchedule { self.fee_schedule }

    /// Base (fee tier 0) maker fee, gets collected only on position
    /// opening/increasing.
    ///
    /// Use [`Self::maker_fee_for_tier`] with an account's
    /// [`Account::fee_tier`] for the rate that account is actually charged.
    pub fn maker_fee(&self) -> UD64 { self.fee_schedule.base_maker_fee() }

    /// Base (fee tier 0) taker fee, gets collected only on position
    /// opening/increasing.
    ///
    /// Use [`Self::taker_fee_for_tier`] with an account's
    /// [`Account::fee_tier`] for the rate that account is actually charged.
    pub fn taker_fee(&self) -> UD64 { self.fee_schedule.base_taker_fee() }

    /// Maker fee charged to an account of the given fee tier.
    pub fn maker_fee_for_tier(&self, tier: types::FeeTier) -> UD64 {
        self.fee_schedule.maker_fee(tier)
    }

    /// Taker fee charged to an account of the given fee tier.
    pub fn taker_fee_for_tier(&self, tier: types::FeeTier) -> UD64 {
        self.fee_schedule.taker_fee(tier)
    }

    /// Minimal initial margin fraction required to open a position.
    pub fn initial_margin(&self) -> UD64 { self.initial_margin }

    /// Minimal maintenance margin fraction required to keep a position.
    pub fn maintenance_margin(&self) -> UD64 { self.maintenance_margin }

    /// The price last trade was executed at.
    pub fn last_price(&self) -> UD64 { self.last_price }

    /// Instant the last trade was executed at.
    /// Block number available only from real-time events, not from the initial
    /// snapshot.
    pub fn last_price_instant(&self) -> types::StateInstant {
        types::StateInstant::new(
            self.last_price_block.unwrap_or_default(),
            self.last_price_timestamp,
        )
    }

    /// Unix timestamp (in seconds) of the last trade.
    pub fn last_price_timestamp(&self) -> u64 { self.last_price_timestamp }

    /// Mark price of the contract.
    pub fn mark_price(&self) -> UD64 { self.mark_price }

    /// Instant the mark price was updated at.
    /// Block number available only from real-time events, not from the initial
    /// snapshot.
    pub fn mark_price_instant(&self) -> types::StateInstant {
        types::StateInstant::new(
            self.mark_price_block.unwrap_or_default(),
            self.mark_price_timestamp,
        )
    }

    /// Unix timestamp (in seconds) of the most recent mark price update.
    pub fn mark_price_timestamp(&self) -> u64 { self.mark_price_timestamp }

    /// Indicates that the mark price is obsolete and will not be accepted
    /// during the order/position settlement
    pub fn is_mark_price_obsolete(&self) -> bool {
        self.mark_price_timestamp + self.price_max_age_sec <= self.instant.block_timestamp()
    }

    /// Oracle price of the contract.
    pub fn oracle_price(&self) -> UD64 { self.oracle_price }

    /// Instant the oracle price was updated at.
    /// Block number available only from real-time events, not from the initial
    /// snapshot.
    pub fn oracle_price_instant(&self) -> types::StateInstant {
        types::StateInstant::new(
            self.oracle_price_block.unwrap_or_default(),
            self.oracle_price_timestamp,
        )
    }

    /// Unix timestamp (in seconds) of the most recent oracle price update.
    pub fn oracle_price_timestamp(&self) -> u64 { self.oracle_price_timestamp }

    /// Indicates that the oracle price is obsolete and will not be accepted
    /// during the order/position settlement
    pub fn is_oracle_price_obsolete(&self) -> bool {
        self.oracle_price_timestamp + self.price_max_age_sec <= self.instant.block_timestamp()
    }

    /// The funding rate applied at the previous funding event.
    pub fn funding_rate(&self) -> D64 {
        if let Some((next, bl)) = self.next_funding_rate.zip(self.next_funding_event_block)
            && bl <= self.state_instant.block_number()
        {
            next
        } else {
            self.prev_funding_rate
        }
    }

    /// If the next funding rate has been set.
    pub fn has_next_funding_rate(&self) -> bool {
        self.next_funding_rate.is_some()
            && self
                .next_funding_event_block
                .is_some_and(|bl| bl > self.state_instant.block_number())
    }

    /// The next funding rate, if scheduled.
    pub fn next_funding_rate(&self) -> Option<D64> {
        if self.has_next_funding_rate() { self.next_funding_rate } else { None }
    }

    /// Starting block number of funding intervals.
    /// Use [`Exchange::funding_interval_blocks`] to get interval "duration" in
    /// blocks.
    pub fn funding_start_block(&self) -> u64 { self.funding_start_block }

    /// The block number of the next funding event, if scheduled.
    pub fn next_funding_event_block(&self) -> Option<u64> { self.next_funding_event_block }

    /// Feed ID of ChainLink DataStreams price oracle.
    pub fn oracle_feed_id(&self) -> B256 { self.oracle_feed_id }

    /// If perpetual contract relues on oracle prices.
    pub fn is_oracle_used(&self) -> bool { self.is_oracle_used }

    /// Max age in seconds for oracle/mark prices.
    pub fn price_max_age_sec(&self) -> u64 { self.price_max_age_sec }

    /// Get a specific order by ID.
    pub fn get_order(&self, order_id: types::OrderId) -> Option<&Order> {
        self.l3_book.get_order(order_id).map(|o| &*(*o))
    }

    /// Total number of orders in the book.
    pub fn total_orders(&self) -> usize { self.l3_book.total_orders() }

    /// Up to date L3 order book.
    pub fn l3_book(&self) -> &OrderBook { &self.l3_book }

    /// Open interest size.
    pub fn open_interest(&self) -> UD128 { self.open_interest }

    /// Open interest amount.
    pub fn open_interest_amount(&self) -> UD128 { self.open_interest * self.last_price.resize() }

    pub(crate) fn base_price(&self) -> UD64 { self.base_price }

    pub(crate) fn update_state_instant(&mut self, instant: types::StateInstant) {
        // Update state instant first
        self.state_instant = instant;

        // Check for expired orders
        self.l3_book.check_expired(instant);
    }

    /// If a scheduled funding payment takes effect at `instant` (i.e. this is
    /// the funding-event block), returns the now-effective rate together with
    /// the per-unit payment, and consumes the payment so it cannot fire again;
    /// otherwise returns `None`.
    ///
    /// Funding is effective-dated: the payment was scheduled by an earlier
    /// `FundingEventCompleted` for this later block. `Exchange::apply_events`
    /// applies it in Pass 1 — to every position on its **pre-event** size,
    /// before the block's size-changing events — matching the contract, which
    /// settles a funding-event block at the new funding sum regardless of
    /// same-block decreases.
    pub(crate) fn take_funding_payment(
        &mut self,
        instant: types::StateInstant,
    ) -> Option<(D64, D256)> {
        if self
            .next_funding_event_block
            .is_some_and(|fe| fe == instant.block_number())
        {
            let rate = self.next_funding_rate.unwrap_or(self.prev_funding_rate);
            self.next_funding_payment
                .take()
                .map(|payment| (rate, payment))
        } else {
            None
        }
    }

    pub(crate) fn add_order(&mut self, order: Order) -> Result<(), DexError> {
        self.l3_book
            .add_order(&order)
            .map_err(|err| DexError::OrderBook(self.id, err))?;
        Ok(())
    }

    /// Add orders from a snapshot, reconstructing FIFO order from linked list
    /// pointers.
    ///
    /// Uses the `prev_order_id`/`next_order_id` fields from the snapshot to
    /// determine the correct queue position within each price level.
    pub(crate) fn add_orders_from_snapshot(&mut self, orders: Vec<Order>) -> Result<(), DexError> {
        self.l3_book
            .add_orders_from_snapshot(&orders)
            .map_err(|err| DexError::OrderBook(self.id, err))?;
        Ok(())
    }

    pub(crate) fn update_order(&mut self, order: Order) -> Result<(), DexError> {
        let prev = self
            .l3_book
            .get_order(order.order_id())
            .cloned()
            .ok_or(DexError::OrderNotFound(self.id, order.order_id()))?;

        if prev.price() != order.price() {
            // Price changed: remove from old level, add to new level (back of queue)
            self.l3_book
                .remove_order(&prev)
                .map_err(|err| DexError::OrderBook(self.id, err))?;
            self.l3_book
                .add_order(&order)
                .map_err(|err| DexError::OrderBook(self.id, err))?;
        } else if order.size() > prev.size() {
            // Size INCREASED at same price: move to back of queue (loses priority)
            self.l3_book
                .move_to_back(&order, &prev)
                .map_err(|err| DexError::OrderBook(self.id, err))?;
        } else if prev.expiry_block() > 0
            && prev.expiry_block() < order.instant().block_number()
            && prev.expiry_block() != order.expiry_block()
        {
            // Expired order got new expiry: move to back of queue (loses priority)
            self.l3_book
                .move_to_back(&order, &prev)
                .map_err(|err| DexError::OrderBook(self.id, err))?;
        } else {
            // Size decreased or unchanged: keep queue position
            self.l3_book
                .update_order(&order, &prev)
                .map_err(|err| DexError::OrderBook(self.id, err))?;
        }
        Ok(())
    }

    pub(crate) fn remove_order(&mut self, order_id: types::OrderId) -> Result<Order, DexError> {
        let order = self
            .l3_book
            .get_order(order_id)
            .cloned()
            .ok_or(DexError::OrderNotFound(self.id, order_id))?;
        self.l3_book
            .remove_order(&order)
            .map_err(|err| DexError::OrderBook(self.id, err))
    }

    /// Moves the contract to `status`; returns whether that changed it.
    pub(crate) fn update_status(
        &mut self,
        instant: types::StateInstant,
        status: PerpetualStatus,
        funding_interval: u64,
    ) -> bool {
        let changed = self.status != status;
        self.status = status;
        self.instant = instant;
        // Funding start block is set on first unpausing. The anchor is the
        // first funding-grid block after the unpause, not the unpause block
        // itself - see `next_funding_event_block`.
        if status.is_operational() && self.funding_start_block == 0 {
            self.funding_start_block =
                next_funding_event_block(instant.block_number(), funding_interval)
        }
        changed
    }

    pub(crate) fn update_fee_schedule(
        &mut self,
        instant: types::StateInstant,
        fee_schedule: FeeSchedule,
    ) {
        self.fee_schedule = fee_schedule;
        self.instant = instant;
    }

    /// Repoints the contract at another schedule, keeping the rates when the
    /// new key is the contract's own custom schedule - the `FeeScheduleSet`
    /// under that id carries the values in that case.
    pub(crate) fn update_fee_schedule_key(
        &mut self,
        instant: types::StateInstant,
        key: FeeScheduleKey,
    ) {
        self.fee_schedule = self.fee_schedule.with_key(key);
        self.instant = instant;
    }

    pub(crate) fn update_base_maker_fee(&mut self, instant: types::StateInstant, maker_fee: UD64) {
        self.fee_schedule = self.fee_schedule.with_base_maker_fee(maker_fee);
        self.instant = instant;
    }

    pub(crate) fn update_base_taker_fee(&mut self, instant: types::StateInstant, taker_fee: UD64) {
        self.fee_schedule = self.fee_schedule.with_base_taker_fee(taker_fee);
        self.instant = instant;
    }

    pub(crate) fn update_initial_margin(
        &mut self,
        instant: types::StateInstant,
        initial_margin: UD64,
    ) {
        self.initial_margin = initial_margin;
        self.instant = instant;
    }

    pub(crate) fn update_maintenance_margin(
        &mut self,
        instant: types::StateInstant,
        maintenance_margin: UD64,
    ) {
        self.maintenance_margin = maintenance_margin;
        self.instant = instant;
    }

    pub(crate) fn update_last_price(&mut self, instant: types::StateInstant, last_price: UD64) {
        self.last_price = last_price;
        self.last_price_block = Some(instant.block_number());
        self.last_price_timestamp = instant.block_timestamp();
        self.instant = instant;
    }

    pub(crate) fn update_mark_price(&mut self, instant: types::StateInstant, mark_price: UD64) {
        self.mark_price = mark_price;
        self.mark_price_block = Some(instant.block_number());
        self.mark_price_timestamp = instant.block_timestamp();
        self.instant = instant;
    }

    pub(crate) fn update_oracle_price(&mut self, instant: types::StateInstant, oracle_price: UD64) {
        self.oracle_price = oracle_price;
        self.oracle_price_block = Some(instant.block_number());
        self.oracle_price_timestamp = instant.block_timestamp();
        self.instant = instant;
    }

    pub(crate) fn update_funding(
        &mut self,
        instant: types::StateInstant,
        funding_rate: D64,
        funding_payment: D256,
        block_num: u64,
    ) {
        if let Some(next) = self.next_funding_rate
            && self
                .next_funding_event_block
                .expect("next_funding_event_block set")
                < block_num
        {
            self.prev_funding_rate = next;
        }
        self.next_funding_rate = Some(funding_rate);
        self.next_funding_payment = Some(funding_payment);
        self.next_funding_event_block = Some(block_num);
        self.instant = instant;
    }

    pub(crate) fn update_funding_sum_scaling_exp(&mut self, instant: types::StateInstant, exp: u8) {
        // Funding sum converter applies to PNS funding payments/sums,
        // so combines specified scaling exponent and price decimals
        self.funding_sum_converter = num::Converter::new(exp + self.price_converter.decimals());
        self.instant = instant;
    }

    pub(crate) fn update_oracle_feed_id(
        &mut self,
        instant: types::StateInstant,
        oracle_feed_id: B256,
    ) {
        self.oracle_feed_id = oracle_feed_id;
        self.instant = instant;
    }

    pub(crate) fn update_is_oracle_used(
        &mut self,
        instant: types::StateInstant,
        is_oracle_used: bool,
    ) {
        self.is_oracle_used = is_oracle_used;
        self.instant = instant;
    }

    pub(crate) fn update_price_max_age_sec(
        &mut self,
        instant: types::StateInstant,
        price_max_age_sec: u64,
    ) {
        self.price_max_age_sec = price_max_age_sec;
        self.instant = instant;
    }

    pub(crate) fn update_open_interest(
        &mut self,
        instant: types::StateInstant,
        prev_size: UD64,
        new_size: UD64,
    ) {
        self.open_interest -= prev_size.resize();
        self.open_interest += new_size.resize();
        self.instant = instant;
    }

    /// Every position is gone: a completed unwind settled them all, whether
    /// or not this client tracked the accounts holding them.
    pub(crate) fn clear_open_interest(&mut self, instant: types::StateInstant) {
        self.open_interest = UD128::ZERO;
        self.instant = instant;
    }

    /// Create a minimal Perpetual for testing purposes.
    #[cfg(test)]
    pub(crate) fn for_testing(id: types::PerpetualId) -> Self { Self::testing(id) }

    // Only reachable from `for_testing` (#[cfg(test)]) and `for_test`
    // (#[cfg(any(test, feature = "test-utils"))]), so unused in normal builds.
    #[cfg(any(test, feature = "test-utils"))]
    fn testing(id: types::PerpetualId) -> Self {
        Self {
            instant: types::StateInstant::new(0, 0),
            state_instant: types::StateInstant::new(0, 0),
            id,
            name: "TEST".to_string(),
            symbol: "TEST".to_string(),
            status: PerpetualStatus::Operational,
            price_converter: num::Converter::new(0),
            size_converter: num::Converter::new(0),
            leverage_converter: num::Converter::new(2),
            fee_converter: num::fee_converter(),
            funding_rate_converter: num::Converter::new(5),
            funding_sum_converter: num::Converter::new(0),
            base_price: UD64::ZERO,
            fee_schedule: FeeSchedule::flat(FeeScheduleKey::Default, UD64::ZERO, UD64::ZERO),
            initial_margin: UD64::ZERO,
            maintenance_margin: UD64::ZERO,
            last_price: UD64::ZERO,
            last_price_block: None,
            last_price_timestamp: 0,
            mark_price: UD64::ZERO,
            mark_price_block: None,
            mark_price_timestamp: 0,
            oracle_price: UD64::ZERO,
            oracle_price_block: None,
            oracle_price_timestamp: 0,
            prev_funding_rate: D64::ZERO,
            next_funding_rate: None,
            next_funding_payment: None,
            next_funding_event_block: None,
            funding_start_block: 0,
            oracle_feed_id: B256::ZERO,
            is_oracle_used: false,
            price_max_age_sec: 0,
            l3_book: OrderBook::new(),
            open_interest: UD128::ZERO,
        }
    }
}

/// Test utility builders for `Perpetual`.
///
/// Gated behind the `test-utils` feature to keep internal mutation methods
/// (`add_order`, `update_last_price`, etc.) at their current `pub(crate)`
/// visibility. Downstream crates opt in via `features = ["test-utils"]` in
/// their `[dev-dependencies]` so these helpers are never available in
/// production builds.
#[cfg(any(test, feature = "test-utils"))]
impl Perpetual {
    pub fn for_test(id: types::PerpetualId) -> Self { Self::testing(id) }

    /// Precision the perpetual quotes prices, sizes and leverage to, in
    /// decimal places - what [`crate::types::OrderRequestBuilder`] quantizes
    /// an order against.
    pub fn with_precision(mut self, price: u8, size: u8, leverage: u8) -> Self {
        self.price_converter = num::Converter::new(price);
        self.size_converter = num::Converter::new(size);
        self.leverage_converter = num::Converter::new(leverage);
        self
    }

    /// Maximum leverage a position on the perpetual may open at.
    pub fn with_initial_margin(mut self, initial_margin: UD64) -> Self {
        self.initial_margin = initial_margin;
        self
    }

    pub fn with_status(mut self, status: PerpetualStatus) -> Self {
        self.status = status;
        self
    }

    pub fn with_paused(self, is_paused: bool) -> Self {
        self.with_status(if is_paused {
            PerpetualStatus::Paused
        } else {
            PerpetualStatus::Operational
        })
    }

    pub fn with_last_price(mut self, price: UD64) -> Self {
        self.last_price = price;
        self
    }

    pub fn with_last_price_timestamp(mut self, timestamp: u64) -> Self {
        self.last_price_timestamp = timestamp;
        self
    }

    /// One resting order of `r#type`, for testing what a cancel or a change
    /// does with an order that is already on the book.
    pub fn with_order(mut self, r#type: types::OrderType, price: UD64, size: UD64) -> Self {
        use std::num::NonZeroU16;
        let order_id =
            NonZeroU16::new((self.l3_book.total_orders() + 1) as u16).expect("order id overflow");
        let order = Order::for_l3_testing(r#type, price, size, 0, order_id, 0);
        self.l3_book.add_order(&order).expect("failed to add order");
        self
    }

    pub fn with_bid(mut self, price: UD64, size: UD64) -> Self {
        use std::num::NonZeroU16;
        let order_id =
            NonZeroU16::new((self.l3_book.total_orders() + 1) as u16).expect("order id overflow");
        let order = Order::for_l3_testing(types::OrderType::OpenLong, price, size, 0, order_id, 0);
        self.l3_book
            .add_order(&order)
            .expect("failed to add bid order");
        self
    }

    pub fn with_ask(mut self, price: UD64, size: UD64) -> Self {
        use std::num::NonZeroU16;
        let order_id =
            NonZeroU16::new((self.l3_book.total_orders() + 1) as u16).expect("order id overflow");
        let order = Order::for_l3_testing(types::OrderType::OpenShort, price, size, 0, order_id, 0);
        self.l3_book
            .add_order(&order)
            .expect("failed to add ask order");
        self
    }
}

#[cfg(feature = "display")]
impl std::fmt::Display for Perpetual {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use colored::Colorize;
        use tabled::{
            Table,
            settings::{Alignment, Style, object::Cell},
        };

        let mut table = Table::from_iter(vec![
            vec![
                format!(
                    "Last: {}\n{}",
                    self.last_price.to_string().green(),
                    self.last_price_instant()
                ),
                format!(
                    "Mark: {}\n{}",
                    if self.is_mark_price_obsolete() {
                        self.mark_price.to_string().red()
                    } else {
                        self.mark_price.to_string().green()
                    },
                    self.mark_price_instant(),
                ),
                format!(
                    "Oracle: {}\n{}",
                    if self.is_oracle_used {
                        if self.is_oracle_price_obsolete() {
                            self.oracle_price.to_string().red()
                        } else {
                            self.oracle_price.to_string().green()
                        }
                    } else {
                        "N/A".red()
                    },
                    if self.is_oracle_used {
                        self.oracle_price_instant().to_string()
                    } else {
                        "".to_string()
                    },
                ),
                format!(
                    "Funding Rate: {}\nnext: {}",
                    if self.funding_rate().is_negative() {
                        self.funding_rate().to_string().red()
                    } else {
                        self.funding_rate().to_string().green()
                    },
                    if let Some((nfr, nfb)) = self
                        .next_funding_rate()
                        .zip(self.next_funding_event_block())
                    {
                        if nfr.is_negative() {
                            format!("{} @ #{}", nfr, nfb).red()
                        } else {
                            format!("{} @ #{}", nfr, nfb).green()
                        }
                    } else {
                        "TBA".to_string().dimmed()
                    },
                ),
                format!(
                    "Open Interest: {}\namount: ${}",
                    self.open_interest.to_string().cyan(),
                    self.open_interest_amount()
                        .trunc_with_scale(2)
                        .to_string()
                        .cyan(),
                ),
            ],
            vec![
                // Base rates only, plus the schedule they resolve from - the
                // discounted tiers are rendered once per schedule with the
                // exchange rather than repeated per contract
                format!(
                    "Fees: {} / {} (tkr/mkr, {})",
                    self.fee_schedule.base_taker_fee(),
                    self.fee_schedule.base_maker_fee(),
                    self.fee_schedule.key(),
                ),
                format!("Margin: {} / {} (ini/mnt)", self.initial_margin, self.maintenance_margin),
                format!("Price Max Age: {}", self.price_max_age_sec),
                format!("Funding Start: {}", self.funding_start_block),
            ],
        ]);
        table.with(Style::modern());
        table.modify(Cell::new(0, 4), Alignment::right());

        writeln!(
            f,
            "{}\n{}",
            format_args!(
                "{} {}",
                format!("* Perp #{} {}", self.id, self.symbol).bold().cyan(),
                if self.is_operational() {
                    Default::default()
                } else {
                    format!("{} ", self.status.to_string().to_uppercase()).bright_red()
                },
            ),
            table,
        )?;

        // Render the order book in alternate mode
        if f.alternate() && self.l3_book().total_orders() > 0 {
            writeln!(f, "{:}", self.l3_book)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use fastnum::{dec64, dec256, udec64};

    use super::*;

    fn oid(n: u16) -> types::OrderId { NonZeroU16::new(n).expect("test order id must be non-zero") }

    /// One hour of blocks, the funding interval the exchange reports on
    /// mainnet. Any non-trivial value exercises the same arithmetic.
    const INTERVAL: u64 = 8571;

    fn at(block: u64) -> types::StateInstant { types::StateInstant::new(block, 1_700_000_000) }

    #[test]
    fn next_funding_event_block_rounds_up_to_the_grid() {
        assert_eq!(next_funding_event_block(1, INTERVAL), INTERVAL);
        assert_eq!(next_funding_event_block(INTERVAL - 1, INTERVAL), INTERVAL);
        // A block already on the grid advances a whole interval - the event at
        // that block belongs to the schedule already running.
        assert_eq!(next_funding_event_block(INTERVAL, INTERVAL), 2 * INTERVAL);
        assert_eq!(next_funding_event_block(0, INTERVAL), INTERVAL);
        // Every result is on the grid and strictly ahead of the input.
        for block in [1u64, 5_000, 8_570, 8_571, 97_627_404, 99_360_126] {
            let next = next_funding_event_block(block, INTERVAL);
            assert_eq!(next % INTERVAL, 0, "block {block} produced off-grid {next}");
            assert!(next > block, "block {block} produced non-advancing {next}");
        }
    }

    #[test]
    fn status_maps_the_contract_enum_and_keeps_what_it_does_not_know() {
        assert_eq!(PerpetualStatus::from_raw(0), PerpetualStatus::Paused);
        assert_eq!(PerpetualStatus::from_raw(1), PerpetualStatus::UnwindPrepared);
        assert_eq!(PerpetualStatus::from_raw(2), PerpetualStatus::UnwindInitialized);
        assert_eq!(PerpetualStatus::from_raw(3), PerpetualStatus::UnwindStarted);
        assert_eq!(PerpetualStatus::from_raw(4), PerpetualStatus::Operational);
        assert_eq!(PerpetualStatus::from_raw(5), PerpetualStatus::Unknown(5));
        assert_eq!(PerpetualStatus::from_raw(255), PerpetualStatus::Unknown(255));

        // Only Operational trades; the unwind stages are the three in between.
        for raw in 0..=5u8 {
            let status = PerpetualStatus::from_raw(raw);
            assert_eq!(status.is_operational(), raw == 4, "{status}");
            assert_eq!(status.is_unwinding(), (1..=3).contains(&raw), "{status}");
        }
        assert!(!PerpetualStatus::Removed.is_operational());
        assert!(!PerpetualStatus::Removed.is_unwinding());
    }

    #[test]
    fn update_status_reports_a_change_and_anchors_funding_only_on_operational() {
        let mut perp = Perpetual::for_testing(1).with_status(PerpetualStatus::Paused);
        assert!(perp.is_paused());
        assert!(!perp.is_operational());

        // The unwind stages are not an unpause: no funding anchor.
        assert!(perp.update_status(at(100), PerpetualStatus::UnwindPrepared, INTERVAL));
        assert!(!perp.is_paused(), "unwinding is not merely paused");
        assert!(!perp.is_operational());
        assert_eq!(perp.funding_start_block(), 0);
        // Repeating the status is not a change.
        assert!(!perp.update_status(at(101), PerpetualStatus::UnwindPrepared, INTERVAL));

        assert!(perp.update_status(at(102), PerpetualStatus::Operational, INTERVAL));
        assert!(perp.is_operational());
        assert_eq!(perp.funding_start_block(), INTERVAL);
    }

    #[test]
    fn next_funding_event_block_tolerates_a_zero_interval() {
        assert_eq!(next_funding_event_block(1_234, 0), 1_234);
    }

    #[test]
    fn first_unpause_anchors_funding_to_the_grid_not_the_observed_block() {
        let mut perp = Perpetual::for_testing(1);
        assert_eq!(perp.funding_start_block(), 0);

        // Activation part-way through an interval: the observed block is NOT
        // the anchor. Mirrors the mainnet listing at block 97,627,404, which
        // the contract anchored to 97,632,261.
        perp.update_status(at(97_627_404), PerpetualStatus::Operational, INTERVAL);

        assert_eq!(perp.funding_start_block(), 97_632_261);
        assert_eq!(perp.funding_start_block() % INTERVAL, 0);
        assert!(!perp.is_paused());
    }

    #[test]
    fn unpause_on_a_grid_block_anchors_to_the_following_interval() {
        let mut perp = Perpetual::for_testing(1);
        perp.update_status(at(INTERVAL), PerpetualStatus::Operational, INTERVAL);
        assert_eq!(perp.funding_start_block(), 2 * INTERVAL);
    }

    #[test]
    fn funding_anchor_is_written_once_and_survives_a_repause() {
        let mut perp = Perpetual::for_testing(1);

        // The listing batch unpauses and re-pauses in one transaction: the
        // contract is activated but not tradeable. The anchor is taken on the
        // unpause and must not move afterwards.
        perp.update_status(at(97_627_404), PerpetualStatus::Operational, INTERVAL);
        let anchor = perp.funding_start_block();
        assert_eq!(anchor % INTERVAL, 0, "the preserved anchor must be a grid block");
        perp.update_status(at(97_627_404), PerpetualStatus::Paused, INTERVAL);

        assert_eq!(perp.funding_start_block(), anchor);
        assert!(perp.is_paused());

        // A later unpause must not re-anchor either.
        perp.update_status(at(98_000_000), PerpetualStatus::Operational, INTERVAL);
        assert_eq!(perp.funding_start_block(), anchor);
    }

    #[test]
    fn pause_never_sets_the_funding_anchor() {
        let mut perp = Perpetual::for_testing(1);
        perp.update_status(at(97_627_404), PerpetualStatus::Paused, INTERVAL);
        assert_eq!(perp.funding_start_block(), 0);
    }

    #[test]
    fn update_order_expired_order_renewal_moves_to_back() {
        let mut perp = Perpetual::for_testing(1);

        // Create two orders at the same price
        // Order 1: expires at block 100
        // Order 2: no expiry
        let order1 = Order::for_l3_testing(
            types::OrderType::OpenShort, // Ask
            udec64!(100),                // price
            udec64!(1.0),                // size
            50,                          // block_number
            oid(1),                      // order_id
            101,                         // account_id
        )
        .with_expiry_block(100);

        let order2 = Order::for_l3_testing(
            types::OrderType::OpenShort,
            udec64!(100),
            udec64!(2.0),
            50,
            oid(2),
            102,
        );

        // Add orders: FIFO is [1, 2]
        perp.add_order(order1).unwrap();
        perp.add_order(order2).unwrap();

        // Verify initial FIFO order
        let orders: Vec<_> = perp.l3_book.ask_orders().map(|o| o.order_id()).collect();
        assert_eq!(orders, vec![oid(1), oid(2)], "Initial FIFO should be [1, 2]");

        // Now simulate time passing: we're at block 150 (order 1 is expired at block
        // 100) Update order 1 with a new expiry (block 200)
        let order1_renewed = Order::for_l3_testing(
            types::OrderType::OpenShort,
            udec64!(100),
            udec64!(1.0),
            150, // current block
            oid(1),
            101,
        )
        .with_expiry_block(200); // new expiry

        perp.update_order(order1_renewed).unwrap();

        // Order 1 should have moved to back: FIFO is [2, 1]
        let orders: Vec<_> = perp.l3_book.ask_orders().map(|o| o.order_id()).collect();
        assert_eq!(orders, vec![oid(2), oid(1)], "After expiry renewal, FIFO should be [2, 1]");
    }

    #[test]
    fn update_order_non_expired_order_keeps_position() {
        let mut perp = Perpetual::for_testing(1);

        // Create two orders at the same price
        // Order 1: expires at block 100
        let order1 = Order::for_l3_testing(
            types::OrderType::OpenShort,
            udec64!(100),
            udec64!(1.0),
            50,
            oid(1),
            101,
        )
        .with_expiry_block(100);

        let order2 = Order::for_l3_testing(
            types::OrderType::OpenShort,
            udec64!(100),
            udec64!(2.0),
            50,
            oid(2),
            102,
        );

        perp.add_order(order1).unwrap();
        perp.add_order(order2).unwrap();

        // Update order 1 at block 80 (NOT expired yet) with new expiry
        let order1_updated = Order::for_l3_testing(
            types::OrderType::OpenShort,
            udec64!(100),
            udec64!(1.0),
            80, // current block < expiry_block(100)
            oid(1),
            101,
        )
        .with_expiry_block(200);

        perp.update_order(order1_updated).unwrap();

        // Order 1 should keep its position: FIFO is [1, 2]
        let orders: Vec<_> = perp.l3_book.ask_orders().map(|o| o.order_id()).collect();
        assert_eq!(orders, vec![oid(1), oid(2)], "Non-expired order should keep position");
    }

    // ── Funding schedule: effective-dating, single-consumption, prev/next rate
    // boundary ── These pin `take_funding_payment` / `update_funding` /
    // `funding_rate`, which the fix's Pass-1 funding relies on. `for_testing`
    // applies no converter, so scheduled values pass through unchanged.

    #[test]
    fn perpetual_funding_effective_dated_consumed_once() {
        // take_funding_payment yields the scheduled (rate, payment) ONLY at the exact
        // funding-event block, consumes it (cannot fire twice), and never auto-applies
        // a block that was skipped.
        let mut perp = Perpetual::for_testing(1);
        perp.update_funding(types::StateInstant::new(1, 1), dec64!(0.02), dec256!(1.25), 3);

        // Before the event block: not due.
        assert_eq!(perp.take_funding_payment(types::StateInstant::new(2, 2)), None);
        // At the event block: due, exactly once.
        assert_eq!(
            perp.take_funding_payment(types::StateInstant::new(3, 3)),
            Some((dec64!(0.02), dec256!(1.25))),
        );
        // Consumed: a second read at the same block yields nothing.
        assert_eq!(perp.take_funding_payment(types::StateInstant::new(3, 3)), None);
        // A later block never picks up the (already-passed) schedule.
        assert_eq!(perp.take_funding_payment(types::StateInstant::new(4, 4)), None);
    }

    #[test]
    fn perpetual_funding_rate_prev_next_boundary() {
        // funding_rate() reads state_instant: prev while state_instant.block < the
        // event block, next at/after it. state_instant advances only via
        // update_state_instant (NOT update_funding / take_funding_payment).
        let mut perp = Perpetual::for_testing(2);
        perp.update_funding(types::StateInstant::new(1, 1), dec64!(0.02), dec256!(1.25), 3);

        assert_eq!(perp.funding_rate(), D64::ZERO); // state (0,0): 3 <= 0? no -> prev
        assert!(perp.has_next_funding_rate()); // 3 > 0
        perp.update_state_instant(types::StateInstant::new(2, 2));
        assert_eq!(perp.funding_rate(), D64::ZERO); // 3 <= 2? no -> prev
        perp.update_state_instant(types::StateInstant::new(3, 3));
        assert_eq!(perp.funding_rate(), dec64!(0.02)); // 3 <= 3? yes -> next (at boundary)
        assert!(!perp.has_next_funding_rate()); // 3 > 3? no
        perp.update_state_instant(types::StateInstant::new(4, 4));
        assert_eq!(perp.funding_rate(), dec64!(0.02)); // 3 <= 4? yes -> next
    }

    #[test]
    fn perpetual_update_funding_prev_rollover() {
        // A second update_funding that supersedes an unconsumed schedule (older event
        // block < new block) rolls the old next rate into prev — the only
        // post-construction writer of prev_funding_rate.
        let mut perp = Perpetual::for_testing(3);
        perp.update_funding(types::StateInstant::new(1, 1), dec64!(0.02), dec256!(1.0), 3);
        perp.update_funding(types::StateInstant::new(2, 2), dec64!(0.03), dec256!(2.0), 5);
        // prev is now the superseded 0.02; next is 0.03 @ block 5.
        perp.update_state_instant(types::StateInstant::new(4, 4));
        assert_eq!(perp.funding_rate(), dec64!(0.02)); // 5 <= 4? no -> prev (rolled 0.02)
        perp.update_state_instant(types::StateInstant::new(5, 5));
        assert_eq!(perp.funding_rate(), dec64!(0.03)); // 5 <= 5? yes -> next
    }
}
