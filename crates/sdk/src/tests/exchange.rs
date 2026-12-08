use std::collections::HashMap;

use alloy::primitives::{I256, TxHash, U256};
use fastnum::{UD64, udec64, udec128};

use crate::{
    Chain,
    abi::dex::Exchange::{
        AccountCreated, ContractAddedV2, ContractPaused, ContractRemoved, ExchangeEvents,
        MaintenanceMarginFractionUpdated, MakerOrderFilled, OrderPlaced, PositionClosed,
        PositionOpened, PositionUnwoundV2, PositionUnwoundWithoutPaymentV2, RecycleFeeToAccount,
        UnwindCompleted, UnwindInitializationCleared, UnwindInitialized, UnwindIterationCompleted,
        UnwindPreparationCleared, UnwindPrepared,
    },
    num::Converter,
    state::{
        ContractFeatures, Exchange, FeeSchedule, FeeScheduleKey, FeeScheduleRegistry, OrderContext,
        Perpetual, PerpetualEventType, PerpetualStatus, PositionEventType, StateEvents,
    },
    stream::RawEvent,
    types::{
        self, OrderId, RequestId,
        RequestType::{self, CloseLong},
        StateInstant,
    },
};

const TEST_PERP_ID: u32 = 123456789;
/// A contract the test chain is configured never to track.
const EXCLUDED_PERP_ID: u32 = 30;
/// A contract listed while the test runs, which nothing excludes.
const LISTED_PERP_ID: u32 = 31;

fn create_test_exchange() -> Exchange { create_test_exchange_on(Chain::testnet()) }

fn create_test_exchange_on(chain: Chain) -> Exchange {
    let instant = StateInstant::new(0, 0);
    let collateral_converter = Converter::new(4);

    let perpetuals = HashMap::from([(TEST_PERP_ID, Perpetual::for_testing(TEST_PERP_ID))]);
    let accounts = HashMap::new();

    Exchange::new(
        chain,
        instant,
        ContractFeatures::current(),
        collateral_converter,
        100,
        udec128!(0.001),
        udec128!(0.001),
        udec128!(0.001),
        FeeScheduleRegistry::new(
            FeeSchedule::flat(FeeScheduleKey::Default, UD64::ZERO, UD64::ZERO),
            FeeSchedule::flat(FeeScheduleKey::RwaDefault, UD64::ZERO, UD64::ZERO),
            HashMap::new(),
        ),
        perpetuals,
        accounts,
        false,
        true,
    )
}

fn create_test_order_context(
    request_id: RequestId,
    order_id_opt: Option<OrderId>,
    account_id: types::AccountId,
    request_type: RequestType,
    price: U256,
) -> OrderContext {
    OrderContext {
        perpetual_id: TEST_PERP_ID,
        account_id,
        request_id,
        order_id: order_id_opt,
        r#type: request_type,
        price,
        expiry_block: 100_000_000,
        leverage: U256::from(5),
        post_only: false,
        fill_or_kill: false,
        immediate_or_cancel: false,
        builder: None,
        maker_fills: vec![],
        clearing_remaining_order: false,
        position_closed_at_log_index: None,
    }
}

fn event_account_created(id: u64) -> ExchangeEvents {
    ExchangeEvents::AccountCreated(AccountCreated {
        account: Default::default(),
        id: U256::from(id),
    })
}

fn event_maintenance_margin(margin_fraction_hdths: u64) -> ExchangeEvents {
    ExchangeEvents::MaintenanceMarginFractionUpdated(MaintenanceMarginFractionUpdated {
        perpId: U256::from(TEST_PERP_ID),
        maintMarginFracHdths: U256::from(margin_fraction_hdths),
    })
}

fn event_order_placed(order_id: u64) -> ExchangeEvents {
    ExchangeEvents::OrderPlaced(OrderPlaced {
        orderId: U256::from(order_id),
        lotLNS: U256::from(1),
        lockedBalanceCNS: U256::ZERO,
        amountCNS: I256::ZERO,
        balanceCNS: U256::ZERO,
    })
}

fn event_position_opened(account_id: u64) -> ExchangeEvents {
    ExchangeEvents::PositionOpened(PositionOpened {
        perpId: U256::from(TEST_PERP_ID),
        accountId: U256::from(account_id),
        positionType: 0,
        leverageHdths: U256::ZERO,
        depositCNS: U256::ZERO,
        pnlCollateralizedCNS: "1".parse().unwrap(),
        pricePNS: U256::ZERO,
        lotLNS: U256::ZERO,
        insFeeCNS: U256::ZERO,
        protFeeCNS: U256::ZERO,
    })
}

fn event_position_closed(account_id: u64) -> ExchangeEvents {
    ExchangeEvents::PositionClosed(PositionClosed {
        perpId: U256::from(TEST_PERP_ID),
        accountId: U256::from(account_id),
        positionType: 0,
        pricePNS: U256::ZERO,
        deltaPnlCNS: I256::ZERO,
        fundingCNS: I256::ZERO,
    })
}

fn event_maker_order_filled(account_id: u64, order_id: u64) -> ExchangeEvents {
    ExchangeEvents::MakerOrderFilled(MakerOrderFilled {
        perpId: U256::from(TEST_PERP_ID),
        accountId: U256::from(account_id),
        orderId: U256::from(order_id),
        pricePNS: U256::ZERO,
        lotLNS: U256::ZERO,
        feeCNS: U256::ZERO,
        lockedBalanceCNS: U256::ZERO,
        amountCNS: I256::ZERO,
        balanceCNS: U256::ZERO,
    })
}

fn event_recycle_fee_to_account(
    account_id: u64,
    order_id: u64,
    recycle_fee: u64,
    recycle_balance: u64,
) -> ExchangeEvents {
    ExchangeEvents::RecycleFeeToAccount(RecycleFeeToAccount {
        accountId: U256::from(account_id),
        perpId: U256::from(TEST_PERP_ID),
        orderId: U256::from(order_id),
        recycleFeeCNS: U256::from(recycle_fee),
        recycleBalanceCNS: U256::from(recycle_balance),
    })
}

fn apply_event(
    exchange: &mut Exchange,
    exchange_event: ExchangeEvents,
    order_context: &mut Option<OrderContext>,
    log_index: u64,
) {
    let instant = StateInstant::new(0, 0);
    let raw_event = RawEvent::new(TxHash::ZERO, 0, log_index, exchange_event);
    exchange
        .apply_raw_event(instant, &raw_event, order_context)
        .expect("UT");
}

/// Like [`apply_event`], returning what the event produced.
fn apply_event_collecting(
    exchange: &mut Exchange,
    exchange_event: ExchangeEvents,
    order_context: &mut Option<OrderContext>,
    log_index: u64,
) -> Vec<StateEvents> {
    let instant = StateInstant::new(0, 0);
    let raw_event = RawEvent::new(TxHash::ZERO, 0, log_index, exchange_event);
    exchange
        .apply_raw_event(instant, &raw_event, order_context)
        .expect("UT")
}

/// The status updates among `events`, in order.
fn status_updates(events: &[StateEvents]) -> Vec<PerpetualStatus> {
    events
        .iter()
        .filter_map(|e| match e {
            StateEvents::Perpetual(pe) => match pe.r#type {
                PerpetualEventType::StatusUpdated(status) => Some(status),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn status_of(exchange: &Exchange, perp_id: u32) -> PerpetualStatus {
    exchange.perpetuals().get(&perp_id).expect("UT").status()
}

/// A long position of `lot` at `price` on `perp_id`, in the perpetual's own
/// units (the test perpetual quotes both to zero decimals).
fn event_position_opened_on(perp_id: u32, account_id: u64, price: u64, lot: u64) -> ExchangeEvents {
    ExchangeEvents::PositionOpened(PositionOpened {
        perpId: U256::from(perp_id),
        accountId: U256::from(account_id),
        positionType: 0,
        leverageHdths: U256::from(1000),
        depositCNS: U256::from(10_000),
        pnlCollateralizedCNS: "1".parse().unwrap(),
        pricePNS: U256::from(price),
        lotLNS: U256::from(lot),
        insFeeCNS: U256::ZERO,
        protFeeCNS: U256::ZERO,
    })
}

/// A paid settlement of `account_id`'s position on `perp_id` at the frozen
/// `mark`, leaving the account with `balance_cns`. `pricePNS` is the entry
/// price, deliberately different, as the exit price has to come from the mark.
fn event_position_unwound_on(
    perp_id: u32,
    account_id: u64,
    entry: u64,
    mark: u64,
    balance_cns: u64,
) -> ExchangeEvents {
    ExchangeEvents::PositionUnwoundV2(PositionUnwoundV2 {
        perpId: U256::from(perp_id),
        accountId: U256::from(account_id),
        markPricePNS: U256::from(mark),
        positionType: 0,
        pricePNS: U256::from(entry),
        lotLNS: U256::from(5),
        depositCNS: U256::from(10_000),
        positionFmvCNS: I256::try_from(12_000).unwrap(),
        paymentCNS: U256::from(12_000),
        balanceCNS: U256::from(balance_cns),
        priceResiduePNSQ16: U256::ZERO,
    })
}

fn event_position_unwound_unpaid_on(perp_id: u32, account_id: u64) -> ExchangeEvents {
    ExchangeEvents::PositionUnwoundWithoutPaymentV2(PositionUnwoundWithoutPaymentV2 {
        perpId: U256::from(perp_id),
        accountId: U256::from(account_id),
        markPricePNS: U256::from(110),
        positionType: 0,
        pricePNS: U256::from(100),
        lotLNS: U256::from(5),
        depositCNS: U256::from(10_000),
        positionFmvCNS: I256::try_from(12_000).unwrap(),
        amountOwedCNS: U256::from(12_000),
        priceResiduePNSQ16: U256::ZERO,
    })
}

/// The exchange's pause and unwind events move the contract through every
/// status the contract has, and a status is reported exactly when it changes.
#[test]
fn test_pause_and_unwind_events_move_the_status() {
    let mut exchange = create_test_exchange();
    let mut ctx = None;
    let perp = U256::from(TEST_PERP_ID);
    let mut log_index = 0;
    let mut apply = |exchange: &mut Exchange, event: ExchangeEvents| {
        log_index += 1;
        status_updates(&apply_event_collecting(exchange, event, &mut ctx, log_index))
    };
    let walk: Vec<(ExchangeEvents, PerpetualStatus)> = vec![
        (
            ExchangeEvents::ContractPaused(ContractPaused { perpId: perp, paused: true }),
            PerpetualStatus::Paused,
        ),
        (
            ExchangeEvents::UnwindPrepared(UnwindPrepared { perpId: perp }),
            PerpetualStatus::UnwindPrepared,
        ),
        (
            ExchangeEvents::UnwindPreparationCleared(UnwindPreparationCleared { perpId: perp }),
            PerpetualStatus::Paused,
        ),
        (
            ExchangeEvents::UnwindPrepared(UnwindPrepared { perpId: perp }),
            PerpetualStatus::UnwindPrepared,
        ),
        (
            ExchangeEvents::UnwindInitialized(UnwindInitialized {
                perpId: perp,
                sumPositiveFmvCNS: U256::from(1),
            }),
            PerpetualStatus::UnwindInitialized,
        ),
        (
            ExchangeEvents::UnwindInitializationCleared(UnwindInitializationCleared {
                perpId: perp,
            }),
            PerpetualStatus::UnwindPrepared,
        ),
        (
            ExchangeEvents::UnwindInitialized(UnwindInitialized {
                perpId: perp,
                sumPositiveFmvCNS: U256::from(1),
            }),
            PerpetualStatus::UnwindInitialized,
        ),
        (
            ExchangeEvents::UnwindIterationCompleted(UnwindIterationCompleted {
                perpId: perp,
                positionsUnwound: U256::from(1),
                perpPositionBalanceCNS: U256::ZERO,
                insuranceBalanceCNS: U256::ZERO,
            }),
            PerpetualStatus::UnwindStarted,
        ),
        (
            ExchangeEvents::UnwindCompleted(UnwindCompleted {
                perpId: perp,
                positionsUnwound: U256::from(1),
                perpPositionBalanceCNS: U256::ZERO,
                insuranceBalanceCNS: U256::ZERO,
            }),
            PerpetualStatus::Paused,
        ),
        (
            ExchangeEvents::ContractPaused(ContractPaused { perpId: perp, paused: false }),
            PerpetualStatus::Operational,
        ),
        (
            ExchangeEvents::ContractPaused(ContractPaused { perpId: perp, paused: true }),
            PerpetualStatus::Paused,
        ),
        (
            ExchangeEvents::ContractRemoved(ContractRemoved { perpId: perp }),
            PerpetualStatus::Removed,
        ),
    ];

    assert_eq!(status_of(&exchange, TEST_PERP_ID), PerpetualStatus::Operational);
    for (event, expected) in walk {
        let reported = apply(&mut exchange, event);
        assert_eq!(reported, vec![expected], "reported on the way to {expected}");
        assert_eq!(status_of(&exchange, TEST_PERP_ID), expected);
    }
    assert!(
        exchange.perpetuals().contains_key(&TEST_PERP_ID),
        "a removed contract stays known, as removed"
    );

    // A second iteration leaves the status where it is, and says nothing.
    let mut exchange = create_test_exchange();
    let mut ctx = None;
    for log_index in 1..=3 {
        let reported = status_updates(&apply_event_collecting(
            &mut exchange,
            ExchangeEvents::UnwindIterationCompleted(UnwindIterationCompleted {
                perpId: perp,
                positionsUnwound: U256::from(1),
                perpPositionBalanceCNS: U256::ZERO,
                insuranceBalanceCNS: U256::ZERO,
            }),
            &mut ctx,
            log_index,
        ));
        assert_eq!(
            reported,
            if log_index == 1 { vec![PerpetualStatus::UnwindStarted] } else { vec![] }
        );
    }
}

/// Completion settles every position, those of untracked accounts included,
/// so the open interest is zeroed rather than left to the per-position events
/// this client may not see.
#[test]
fn test_unwind_completion_zeroes_the_open_interest() {
    let mut exchange = create_test_exchange();
    let mut ctx =
        Some(create_test_order_context(1, None, 1, RequestType::OpenLong, U256::from(100)));
    apply_event(&mut exchange, event_account_created(1), &mut ctx, 0);
    apply_event(&mut exchange, event_maintenance_margin(1), &mut ctx, 1);
    apply_event(&mut exchange, event_position_opened_on(TEST_PERP_ID, 1, 100, 5), &mut ctx, 2);
    assert_eq!(
        exchange
            .perpetuals()
            .get(&TEST_PERP_ID)
            .expect("UT")
            .open_interest(),
        udec128!(5)
    );

    // Nobody this client tracks was settled: the open interest still drops.
    let mut ctx = None;
    let events = apply_event_collecting(
        &mut exchange,
        ExchangeEvents::UnwindCompleted(UnwindCompleted {
            perpId: U256::from(TEST_PERP_ID),
            positionsUnwound: U256::from(2),
            perpPositionBalanceCNS: U256::ZERO,
            insuranceBalanceCNS: U256::ZERO,
        }),
        &mut ctx,
        3,
    );
    assert_eq!(
        exchange
            .perpetuals()
            .get(&TEST_PERP_ID)
            .expect("UT")
            .open_interest(),
        udec128!(0)
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            StateEvents::Perpetual(pe)
                if matches!(pe.r#type, PerpetualEventType::OpenInterestUpdated(oi) if oi == udec128!(0))
        )),
        "{events:?}"
    );
}

/// An unwind payout is the account's exchange-wide balance, applied whenever
/// the account is tracked - exactly as a liquidation's is - even when the
/// settled contract is not. A settlement without payment moves no balance.
#[test]
fn test_unwind_payout_reaches_an_account_on_an_untracked_perpetual() {
    let chain = Chain::testnet().with_excluded_perpetuals(vec![EXCLUDED_PERP_ID]);
    let mut exchange = create_test_exchange_on(chain);
    let mut ctx = None;

    apply_event(&mut exchange, event_account_created(1), &mut ctx, 0);
    apply_event(&mut exchange, event_contract_added(EXCLUDED_PERP_ID), &mut ctx, 1);
    let events = apply_event_collecting(
        &mut exchange,
        event_position_unwound_on(EXCLUDED_PERP_ID, 1, 100, 110, 50_000),
        &mut ctx,
        2,
    );
    // Converter::new(4): 50_000 collateral units is 5.0.
    assert_eq!(exchange.accounts().get(&1).expect("UT").balance(), udec128!(5.0));
    assert!(
        events.iter().all(|e| matches!(e, StateEvents::Account(_))),
        "nothing about the untracked contract itself: {events:?}"
    );

    let events = apply_event_collecting(
        &mut exchange,
        event_position_unwound_unpaid_on(EXCLUDED_PERP_ID, 1),
        &mut ctx,
        3,
    );
    assert_eq!(exchange.accounts().get(&1).expect("UT").balance(), udec128!(5.0), "unpaid");
    assert!(events.is_empty(), "{events:?}");
}

/// On a tracked contract the settlement removes the position, valued at the
/// frozen mark the exchange settled it at - not the entry price the event also
/// carries - releases its open interest and applies the payout.
#[test]
fn test_unwound_position_settles_at_the_frozen_mark() {
    let mut exchange = create_test_exchange();
    let mut ctx =
        Some(create_test_order_context(1, None, 1, RequestType::OpenLong, U256::from(100)));
    apply_event(&mut exchange, event_account_created(1), &mut ctx, 0);
    apply_event(&mut exchange, event_maintenance_margin(1), &mut ctx, 1);
    apply_event(&mut exchange, event_position_opened_on(TEST_PERP_ID, 1, 100, 5), &mut ctx, 2);

    let mut ctx = None;
    let events = apply_event_collecting(
        &mut exchange,
        event_position_unwound_on(TEST_PERP_ID, 1, 100, 110, 50_000),
        &mut ctx,
        3,
    );
    let unwound = events
        .iter()
        .find_map(|e| match e {
            StateEvents::Position(pe) => match pe.r#type {
                PositionEventType::Unwound { entry_price, exit_price, size, payment, .. } => {
                    Some((entry_price, exit_price, size, payment))
                },
                _ => None,
            },
            _ => None,
        })
        .expect("an unwound position event");
    assert_eq!(unwound, (udec64!(100), udec64!(110), udec64!(5), udec128!(1.2)));

    let account = exchange.accounts().get(&1).expect("UT");
    assert!(account.positions().is_empty(), "the position is gone");
    assert_eq!(account.balance(), udec128!(5.0));
    assert_eq!(
        exchange
            .perpetuals()
            .get(&TEST_PERP_ID)
            .expect("UT")
            .open_interest(),
        udec128!(0)
    );
}

fn smart_contract_position_closed_inner(request_id: RequestId) -> (Exchange, Option<OrderContext>) {
    let mut exchange = create_test_exchange();

    let mut order_context =
        Some(create_test_order_context(request_id, None, 1, CloseLong, U256::from(123)));

    let account_created = event_account_created(1);
    apply_event(&mut exchange, account_created, &mut order_context, 0);

    let maintenance_margin = event_maintenance_margin(1);
    apply_event(&mut exchange, maintenance_margin, &mut order_context, 1);

    let order_placed = event_order_placed(1);
    apply_event(&mut exchange, order_placed, &mut order_context, 2);

    let position_opened = event_position_opened(1);
    apply_event(&mut exchange, position_opened, &mut order_context, 3);

    let position_closed = event_position_closed(1);
    apply_event(&mut exchange, position_closed, &mut order_context, 4);

    let perps = exchange.perpetuals();
    let perp = perps.get(&TEST_PERP_ID).expect("UT");
    assert!(perp.get_order(OrderId::new(1).expect("UT")).is_some());
    (exchange, order_context)
}

/// A listing of `perp_id` on the exchange-wide default fee schedule. Only the
/// identity and the decimals matter here; the rest of the parameters are left
/// at zero.
fn event_contract_added(perp_id: u32) -> ExchangeEvents {
    ExchangeEvents::ContractAddedV2(ContractAddedV2 {
        perpId: U256::from(perp_id),
        name: format!("PERP{perp_id}"),
        symbol: format!("P{perp_id}"),
        status: 0,
        basePricePNS: U256::ZERO,
        priceDecimals: U256::from(2),
        lotDecimals: U256::from(2),
        initMarginFracHdths: U256::ZERO,
        maintMarginFracHdths: U256::ZERO,
        maxOpenInterestLNS: U256::ZERO,
        unityDescentThreshHdths: U256::ZERO,
        overColDescentThreshHdths: U256::ZERO,
        dcpBorrowThreshHdths: U256::ZERO,
        priceTolPer100K: U256::ZERO,
        marginTol: U256::ZERO,
        marginTolDecimals: U256::ZERO,
        refPriceMaxAgeSec: U256::ZERO,
        absFundingClampPctPer100K: U256::ZERO,
        permCancelMinOrders: U256::ZERO,
        permCancelSegment: U256::ZERO,
        insAmtPer100K: U256::ZERO,
        liqInsAmtPer100K: U256::ZERO,
        liqUserAmtPer100K: U256::ZERO,
        btlRestrictBuyers: false,
        btlPriceThreshPer100K: U256::ZERO,
        btlInsAmtPer100K: U256::ZERO,
        btlUserAmtPer100K: U256::ZERO,
        btlBuyerAmtPer100K: U256::ZERO,
        numPerpetuals: U256::ZERO,
        perpFeeSchedId: FeeScheduleKey::Default.to_raw(),
    })
}

fn event_maker_order_filled_on(perp_id: u32, account_id: u64, balance_cns: u64) -> ExchangeEvents {
    ExchangeEvents::MakerOrderFilled(MakerOrderFilled {
        perpId: U256::from(perp_id),
        accountId: U256::from(account_id),
        orderId: U256::from(1),
        pricePNS: U256::ZERO,
        lotLNS: U256::ZERO,
        feeCNS: U256::ZERO,
        lockedBalanceCNS: U256::ZERO,
        amountCNS: I256::ZERO,
        balanceCNS: U256::from(balance_cns),
    })
}

/// An excluded contract stays untracked when the block that LISTS it is
/// indexed, which is the only way it could re-enter the tracked set after
/// discovery left it out.
#[test]
fn test_excluded_perpetual_is_not_tracked_when_listed() {
    let chain = Chain::testnet().with_excluded_perpetuals(vec![EXCLUDED_PERP_ID]);
    let mut exchange = create_test_exchange_on(chain);
    let mut order_context = None;

    apply_event(&mut exchange, event_contract_added(EXCLUDED_PERP_ID), &mut order_context, 0);
    apply_event(&mut exchange, event_contract_added(LISTED_PERP_ID), &mut order_context, 1);

    assert!(
        !exchange.perpetuals().contains_key(&EXCLUDED_PERP_ID),
        "an excluded contract must not be tracked even once its listing is indexed"
    );
    assert!(
        exchange.perpetuals().contains_key(&LISTED_PERP_ID),
        "a listing that nothing excludes must still be tracked"
    );
}

/// Excluding a contract drops its own state, not the account state that its
/// events happen to carry: a fill reports the account's exchange-wide balance,
/// and an exclusion that swallowed it would freeze the balance of every account
/// trading that contract.
#[test]
fn test_excluded_perpetual_still_applies_account_balance() {
    let chain = Chain::testnet().with_excluded_perpetuals(vec![EXCLUDED_PERP_ID]);
    let mut exchange = create_test_exchange_on(chain);
    let mut order_context = None;

    apply_event(&mut exchange, event_account_created(1), &mut order_context, 0);
    apply_event(&mut exchange, event_contract_added(EXCLUDED_PERP_ID), &mut order_context, 1);
    apply_event(
        &mut exchange,
        event_maker_order_filled_on(EXCLUDED_PERP_ID, 1, 50_000),
        &mut order_context,
        2,
    );

    // Converter::new(4): 50_000 collateral units is 5.0.
    assert_eq!(
        exchange.accounts().get(&1).expect("UT").balance(),
        udec128!(5.0),
        "a fill on an excluded contract must still apply the account balance it reports"
    );
}

#[test]
fn test_smart_contract_position_closed() {
    let maker_client_order_id = 42;
    let (mut exchange, mut order_context) =
        smart_contract_position_closed_inner(maker_client_order_id);

    let maker_order_filled = event_maker_order_filled(1, 1);
    apply_event(&mut exchange, maker_order_filled, &mut order_context, 5);

    let maker_fill = order_context
        .as_ref()
        .and_then(|context| context.maker_fills.first())
        .expect("maker fill exists");
    assert_eq!(maker_fill.maker_client_order_id, Some(maker_client_order_id));

    // PositionClosed -> MakerOrderFilled implies Close Position
    let perps = exchange.perpetuals();
    let perp = perps.get(&TEST_PERP_ID).expect("UT");
    assert!(perp.get_order(OrderId::new(1).expect("UT")).is_none());
}

#[test]
fn test_smart_contract_position_closed_recycling_fee_to_account() {
    let (mut exchange, mut order_context) = smart_contract_position_closed_inner(1);

    let recycle_fee_to_account = event_recycle_fee_to_account(1, 1, 1, 1);
    apply_event(&mut exchange, recycle_fee_to_account, &mut order_context, 5);

    let maker_order_filled = event_maker_order_filled(1, 1);
    apply_event(&mut exchange, maker_order_filled, &mut order_context, 6);

    // PositionClosed -> Any -> MakerOrderFilled implies Close Position
    let perps = exchange.perpetuals();
    let perp = perps.get(&TEST_PERP_ID).expect("UT");
    assert!(perp.get_order(OrderId::new(1).expect("UT")).is_none());
}
