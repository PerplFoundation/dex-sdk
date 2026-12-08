use fastnum::{udec64, udec128};
use perpl_sdk::{
    state::{self, PerpetualStatus},
    testing,
    types::{
        self, OrderRequestBuilderError,
        RequestType::{self, OpenLong, OpenShort},
    },
};

/// Walks a contract through a pause, an unwind and its removal on a live
/// exchange, checking that the indexed state follows the status, settles the
/// positions and balances, and that a snapshot configured with the removed
/// contract still builds.
#[tokio::test]
async fn test_unwind_and_removal() {
    let exchange = testing::TestExchange::new().await;
    let maker = exchange.account(0, 1_000_000).await;
    let taker = exchange.account(1, 100_000).await;
    let btc_perp = exchange.btc_perp().await;
    let eth_perp = exchange.eth_perp().await;

    let o = async |perp: &testing::TestPerp<'_>, acc, r, ot, p, s| {
        _ = perp
            .order(
                acc,
                types::OrderRequest::new(
                    r,
                    perp.id,
                    ot,
                    None,
                    p,
                    s,
                    None,
                    false,
                    false,
                    false,
                    None,
                    udec64!(10),
                    None,
                    None,
                    1000,
                ),
            )
            .await
            .get_receipt()
            .await
            .unwrap();
    };

    // One fully matched pair on BTC: a short the long lifts whole, so the book
    // is left empty (a removal requires that) and both hold a position.
    o(&btc_perp, maker.id, 1, OpenShort, udec64!(100000), udec64!(0.1)).await;
    o(&btc_perp, taker.id, 2, OpenLong, udec64!(100000), udec64!(0.1)).await;

    let (indexer, mut state) = testing::Indexer::new(&exchange).await;
    {
        let snapshot = state.snapshot();
        for perp in [&btc_perp, &eth_perp] {
            let p = snapshot.perpetuals().get(&perp.id).unwrap();
            assert_eq!(p.status(), PerpetualStatus::Operational, "{}", perp.name);
            assert!(p.is_operational());
        }
        assert_eq!(
            snapshot
                .perpetuals()
                .get(&btc_perp.id)
                .unwrap()
                .total_orders(),
            0
        );
        for acc in [&maker, &taker] {
            assert!(
                snapshot
                    .accounts()
                    .get(&acc.id)
                    .unwrap()
                    .positions()
                    .contains_key(&btc_perp.id)
            );
        }
    }
    tokio::spawn(indexer.run(tokio::time::sleep));

    let status = |state: &testing::IndexedState, perp: &testing::TestPerp<'_>| {
        state
            .snapshot()
            .perpetuals()
            .get(&perp.id)
            .unwrap()
            .status()
    };
    let order_on = |state: &testing::IndexedState, perp: &testing::TestPerp<'_>| {
        types::OrderRequest::builder(perp.id, RequestType::OpenLong, udec64!(100000), udec64!(0.1))
            .build(&state.snapshot())
    };

    // ************************************************************************
    // Paused: closed on BTC, open on ETH

    let paused_at = btc_perp.pause().await;
    assert!(state.wait_for(Some(paused_at), None).await);
    assert_eq!(status(&state, &btc_perp), PerpetualStatus::Paused);
    assert_eq!(status(&state, &eth_perp), PerpetualStatus::Operational);
    assert!(matches!(
        order_on(&state, &btc_perp),
        Err(OrderRequestBuilderError::PerpetualNotOperational(id, PerpetualStatus::Paused)) if id == btc_perp.id
    ));
    assert!(order_on(&state, &eth_perp).is_ok());

    // ************************************************************************
    // Unwind stages 1 and 2: still refused, and reported as what they are

    let prepared_at = btc_perp.prepare_unwind().await;
    assert!(state.wait_for(Some(prepared_at), None).await);
    assert_eq!(status(&state, &btc_perp), PerpetualStatus::UnwindPrepared);
    assert!(matches!(
        order_on(&state, &btc_perp),
        Err(OrderRequestBuilderError::PerpetualNotOperational(_, PerpetualStatus::UnwindPrepared))
    ));

    // The settlement value: overstated by half, which only scales the payouts
    // down (the harness documents why that is safe).
    let deposits = {
        let snapshot = state.snapshot();
        [&maker, &taker]
            .iter()
            .map(|acc| {
                snapshot
                    .accounts()
                    .get(&acc.id)
                    .unwrap()
                    .positions()
                    .get(&btc_perp.id)
                    .unwrap()
                    .deposit()
            })
            .fold(udec128!(0), |sum, deposit| sum + deposit)
    };
    let sum_positive_fmv = exchange
        .collateral_converter
        .to_unsigned(deposits * udec128!(2));
    let initialized_at = btc_perp.init_unwind(sum_positive_fmv).await;
    assert!(state.wait_for(Some(initialized_at), None).await);
    assert_eq!(status(&state, &btc_perp), PerpetualStatus::UnwindInitialized);

    // ************************************************************************
    // Unwind stage 3, in one call: both positions settled and paid, back to
    // Paused, no open interest left

    let balances_before = (maker.balance().await, taker.balance().await);
    let unwound_at = btc_perp.unwind(100, false).await;
    assert!(state.wait_for(Some(unwound_at), None).await);
    // Read on chain before taking the snapshot lock: the guard must not be
    // held across an await.
    let balances_after = (maker.balance().await, taker.balance().await);
    {
        let snapshot = state.snapshot();
        let btc = snapshot.perpetuals().get(&btc_perp.id).unwrap();
        assert_eq!(btc.status(), PerpetualStatus::Paused);
        assert_eq!(btc.open_interest(), udec128!(0));
        for (acc, before, after) in [
            (&maker, balances_before.0, balances_after.0),
            (&taker, balances_before.1, balances_after.1),
        ] {
            let account = snapshot.accounts().get(&acc.id).unwrap();
            assert!(!account.positions().contains_key(&btc_perp.id), "account {}", acc.id);
            assert!(after > before, "account {} was paid", acc.id);
            assert_eq!(account.balance(), after, "account {} as on chain", acc.id);
        }
    }

    // ************************************************************************
    // Removed: still known, as removed; ETH untouched throughout

    let removed_at = btc_perp.remove().await;
    assert!(state.wait_for(Some(removed_at), None).await);
    assert_eq!(status(&state, &btc_perp), PerpetualStatus::Removed);
    assert!(matches!(
        order_on(&state, &btc_perp),
        Err(OrderRequestBuilderError::PerpetualNotOperational(_, PerpetualStatus::Removed))
    ));
    assert_eq!(status(&state, &eth_perp), PerpetualStatus::Operational);
    assert!(order_on(&state, &eth_perp).is_ok());

    // A client configured with the contract before its removal still boots:
    // the stale entry is left out instead of failing the snapshot.
    let chain = exchange.chain();
    assert!(chain.perpetuals().contains(&btc_perp.id), "the harness still names it");
    let snapshot = state::SnapshotBuilder::new(&chain, exchange.provider.clone())
        .build()
        .await
        .expect("a snapshot naming a removed contract");
    assert!(!snapshot.perpetuals().contains_key(&btc_perp.id));
    assert!(snapshot.perpetuals().contains_key(&eth_perp.id));
}
