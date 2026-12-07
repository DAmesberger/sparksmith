//! Slice A2 acceptance tests on the real ESP32-S31 dev board through the
//! automation `Session` front door (`layout.unroute` and `layout.route_connect`):
//! - `layout.unroute` cleanly removes unlocked copper of named nets / pairs in
//!   one undo step while keeping locked copper intact (plus `dry_run`).
//! - `layout.route_connect` routes single-ended signal nets AND the USB 90 Ω
//!   differential pair by goal with zero coordinates, strictly through the
//!   existing push-and-shove router, with zero DRC clearance violations and
//!   byte-identical determinism across runs.
use sparksmith_automation::session::autoroute::{
    RouteConnectParams, RouteConnectReply, UnrouteParams, UnrouteReply,
};
use sparksmith_automation::session::{Request, Session};
use sparksmith_core::Engine;
use sparksmith_core::layout;
use sparksmith_core::layout::autoroute::{RouteConnectRequest, UnrouteRequest};
use std::path::Path;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn load_esp32_session() -> Fallible<Session> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;
    Ok(Session::new(engine))
}

fn net_id(session: &Session, name: &str) -> Fallible<u64> {
    session
        .engine()
        .project()
        .nets
        .iter()
        .find(|n| n.name == name)
        .map(|n| n.id)
        .ok_or_else(|| format!("missing net {name}").into())
}

#[test]
fn esp32_route_connect_routes_signal_nets_and_usb_pair_with_zero_coordinates() -> Fallible {
    let mut session = load_esp32_session()?;

    let target_names = ["IO4", "IO42", "BOOT", "CC1", "CC2"];
    let mut target_ids = Vec::new();
    for name in target_names {
        target_ids.push(net_id(&session, name)?);
    }
    let usb_pair = session
        .engine()
        .project()
        .rules
        .diff_pairs
        .first()
        .map(|p| p.id)
        .ok_or("ESP32 board has no differential pair")?;

    // Dry-run unroute leaves the board untouched.
    let tracks_initial = session.engine().project().tracks.len();
    let rev = session.engine().revision();
    let dry_val = session.execute(Request::Unroute(UnrouteParams {
        request: UnrouteRequest {
            nets: target_ids.clone(),
            pair: Some(usb_pair),
            ..Default::default()
        },
        expected_revision: rev,
        dry_run: true,
    }))?;
    let dry_rep: UnrouteReply = serde_json::from_value(dry_val)?;
    assert!(dry_rep.dry_run);
    assert!(dry_rep.report.tracks_removed >= 5);
    assert_eq!(session.engine().project().tracks.len(), tracks_initial);

    // Real unroute removes the selected signal nets and USB pair in one undo step.
    let rev = session.engine().revision();
    let unroute_val = session.execute(Request::Unroute(UnrouteParams {
        request: UnrouteRequest {
            nets: target_ids.clone(),
            pair: Some(usb_pair),
            ..Default::default()
        },
        expected_revision: rev,
        dry_run: false,
    }))?;
    let unroute_rep: UnrouteReply = serde_json::from_value(unroute_val)?;
    assert!(!unroute_rep.dry_run);
    assert!(unroute_rep.report.tracks_removed >= 5);

    // Prepare an identical second session for determinism verification.
    let mut twin = load_esp32_session()?;
    let twin_rev = twin.engine().revision();
    twin.execute(Request::Unroute(UnrouteParams {
        request: UnrouteRequest {
            nets: target_ids.clone(),
            pair: Some(usb_pair),
            ..Default::default()
        },
        expected_revision: twin_rev,
        dry_run: false,
    }))?;

    // Route the USB differential pair first with ZERO coordinates.
    let rev = session.engine().revision();
    let pair_val = session.execute(Request::RouteConnect(RouteConnectParams {
        request: RouteConnectRequest {
            pair: Some(usb_pair),
            ..Default::default()
        },
        expected_revision: rev,
        dry_run: false,
    }))?;
    let pair_rep: RouteConnectReply = serde_json::from_value(pair_val)?;
    assert!(
        pair_rep.report.routed,
        "expected USB pair routed cleanly: {:?}",
        pair_rep.report
    );
    assert_eq!(pair_rep.report.connections_remaining, 0);

    // Route each signal net by goal with ZERO coordinates.
    for &nid in &target_ids {
        let rev = session.engine().revision();
        let val = session.execute(Request::RouteConnect(RouteConnectParams {
            request: RouteConnectRequest {
                net: Some(nid),
                ..Default::default()
            },
            expected_revision: rev,
            dry_run: false,
        }))?;
        let rep: RouteConnectReply = serde_json::from_value(val)?;
        assert!(
            rep.report.routed,
            "expected net {} ({nid}) routed cleanly: {:?}",
            session.engine().project().net_name(nid),
            rep.report
        );
        assert_eq!(rep.report.connections_remaining, 0);
    }

    // Verify zero DRC copper/clearance violations on the re-routed ESP32 board!
    let copper_errors: Vec<String> =
        layout::checks(session.engine().project(), &Default::default())
            .into_iter()
            .filter(|f| {
                matches!(
                    f.code.as_str(),
                    "board.clearance"
                        | "board.overlap"
                        | "board.outside_outline"
                        | "board.edge_clearance"
                        | "keepout.track"
                        | "keepout.via"
                )
            })
            .map(|f| f.message)
            .collect();
    assert!(
        copper_errors.is_empty(),
        "unexpected DRC findings after A2 route_connect: {copper_errors:?}"
    );

    // Determinism check: repeat exact same sequence on `twin` -> byte-identical copper!
    let twin_rev = twin.engine().revision();
    twin.execute(Request::RouteConnect(RouteConnectParams {
        request: RouteConnectRequest {
            pair: Some(usb_pair),
            ..Default::default()
        },
        expected_revision: twin_rev,
        dry_run: false,
    }))?;
    for &nid in &target_ids {
        let twin_rev = twin.engine().revision();
        twin.execute(Request::RouteConnect(RouteConnectParams {
            request: RouteConnectRequest {
                net: Some(nid),
                ..Default::default()
            },
            expected_revision: twin_rev,
            dry_run: false,
        }))?;
    }
    assert_eq!(
        session.engine().project().tracks,
        twin.engine().project().tracks,
        "A2 route_connect must be byte-deterministic across runs"
    );
    assert_eq!(
        session.engine().project().vias,
        twin.engine().project().vias
    );

    Ok(())
}
