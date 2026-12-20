use std::{collections::HashMap, net::IpAddr};

use asic_rs_core::{
    data::{
        collector::{DataCollector, DataField},
        command::MinerCommand,
        hashrate::HashRateUnit,
        miner::MinerData,
        operating_state::OperatingState,
    },
    test::api::MockAPIClient,
    traits::miner::GetMinerData,
};
use asic_rs_makes_antminer::models::AntMinerModel;
use serde_json::{Value, json};

use crate::{backends::MujinaV0, firmware::MujinaCompatibleModel};

/// `GET /api/v0/miner` from Mujina on an S19j Pro with one hashboard,
/// 100 minutes after start-up. The pool address is a documentation one.
const S19JPRO_MINER: &str = include_str!("s19jpro_miner.json");
/// `GET /api/v0/boards` from the same miner at the same time: one board
/// with a PIC, four LM75A board sensors, a fan without a tachometer, and
/// one thread of 126 BM1362 chips.
const S19JPRO_BOARDS: &str = include_str!("s19jpro_boards.json");
/// `GET /api/v0/boards` for a Bitaxe Gamma and a faulted EmberOne, built
/// by hand from the shapes in Mujina's docs/api.md, not captured.
const DOCS_TWO_BOARDS: &str = include_str!("docs_two_boards.json");

fn s19jpro() -> MujinaV0 {
    MujinaV0::new(
        IpAddr::from([127, 0, 0, 1]),
        MujinaCompatibleModel::AntMiner(AntMinerModel::S19jPro),
    )
}

fn unknown() -> MujinaV0 {
    MujinaV0::new(
        IpAddr::from([127, 0, 0, 1]),
        crate::firmware::model_from_board("EmberOne00"),
    )
}

async fn read(
    miner: &MujinaV0,
    miner_response: Value,
    boards_response: Value,
    fields: Option<&[DataField]>,
) -> MinerData {
    let client = MockAPIClient::new(HashMap::from([
        (
            MinerCommand::WebAPI {
                command: "miner",
                parameters: None,
            },
            miner_response,
        ),
        (
            MinerCommand::WebAPI {
                command: "boards",
                parameters: None,
            },
            boards_response,
        ),
    ]));
    let mut collector = DataCollector::new_with_client(miner, &client);
    let data = match fields {
        Some(fields) => collector.collect(fields).await,
        None => collector.collect_all().await,
    };
    miner.parse_data(data)
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn terahash(rate: &Option<asic_rs_core::data::hashrate::HashRate>) -> f64 {
    rate.clone().unwrap().as_unit(HashRateUnit::TeraHash).value
}

#[tokio::test]
async fn parse_data_s19jpro_with_one_hashboard() {
    let miner = s19jpro();
    let data = read(&miner, json(S19JPRO_MINER), json(S19JPRO_BOARDS), None).await;

    assert_eq!(data.uptime.map(|u| u.as_secs()), Some(6000));
    assert!(data.is_mining);
    assert_eq!(data.operating_state, Some(OperatingState::Mining {}));
    assert!((terahash(&data.hashrate) - 15.508).abs() < 0.001);
    assert!((terahash(&data.expected_hashrate) - 14.85).abs() < 0.001);

    // One chain is hashing; the model's other two boards show as missing.
    assert_eq!(data.hashboards.len(), 3);
    let chain = &data.hashboards[0];
    assert_eq!(chain.active, Some(true));
    assert_eq!(chain.expected_chips, Some(126));
    assert_eq!(chain.working_chips, Some(126));
    assert_eq!(chain.chips.len(), 126);
    // Measured from the chips' nonces, against 14.85 TH/s from the clock.
    assert!((terahash(&chain.hashrate) - 14.630).abs() < 0.001);
    assert!((terahash(&chain.expected_hashrate) - 14.85).abs() < 0.001);
    // The hottest of the four board sensors; the 50 C target is a setting.
    assert!((chain.board_temperature.unwrap().as_celsius() - 50.0).abs() < 0.01);
    assert!(chain.outlet_chip_temperature.is_none());
    // The chips run straight off the 12 V supply.
    assert!((chain.voltage.unwrap().as_volts() - 12.037).abs() < 0.001);
    assert_eq!(data.hashboards[1].active, None);
    assert_eq!(data.hashboards[2].hashrate, None);

    // One fan, without a tachometer.
    assert_eq!(data.fans.len(), 1);
    assert!(data.fans[0].rpm.is_none());
    // No power meter on a fixed supply.
    assert!(data.wattage.is_none());

    let pools = &data.pools[0].pools;
    assert_eq!(pools.len(), 1);
    assert_eq!(
        pools[0].url.as_ref().unwrap().to_string(),
        "stratum+tcp://192.0.2.10:23334"
    );
}

#[tokio::test]
async fn parse_data_two_boards_from_the_docs() {
    let miner = unknown();
    let data = read(&miner, json(S19JPRO_MINER), json(DOCS_TWO_BOARDS), None).await;

    // Board keys in order: the Bitaxe, then the EmberOne.
    assert_eq!(data.hashboards.len(), 2);
    let bitaxe = &data.hashboards[0];
    assert_eq!(bitaxe.active, Some(true));
    assert!((terahash(&bitaxe.hashrate) - 1.05).abs() < 0.001);
    assert!((bitaxe.outlet_chip_temperature.unwrap().as_celsius() - 58.0).abs() < 0.01);
    assert!((bitaxe.voltage.unwrap().as_volts() - 1.15).abs() < 0.001);
    assert!(bitaxe.board_temperature.is_none());

    // A faulted board isn't active, and its chain is off.
    let ember = &data.hashboards[1];
    assert_eq!(ember.active, Some(false));
    assert_eq!(ember.working_chips, Some(11));
    assert!((ember.board_temperature.unwrap().as_celsius() - 71.0).abs() < 0.01);
    assert!((terahash(&ember.hashrate) - 0.0).abs() < 0.001);

    // Three fans in board order, one without a tachometer.
    assert_eq!(data.fans.len(), 3);
    assert_eq!(data.fans[2].position, 2);
    // The regulators' measured power, summed.
    assert!((data.wattage.unwrap().as_watts() - 15.2).abs() < 0.01);
}

#[tokio::test]
async fn paused_miner_is_not_mining() {
    let miner = s19jpro();
    let mut response = json(S19JPRO_MINER);
    response["paused"] = json!(true);
    let data = read(
        &miner,
        response,
        json(S19JPRO_BOARDS),
        Some(&[DataField::IsMining, DataField::OperatingState]),
    )
    .await;

    assert!(!data.is_mining);
    assert_eq!(data.operating_state, Some(OperatingState::Paused {}));
}

#[tokio::test]
async fn unreachable_miner_is_not_mining() {
    let miner = s19jpro();
    let data = read(&miner, Value::Null, Value::Null, None).await;

    assert!(!data.is_mining);
    assert_eq!(data.operating_state, None);
    assert!(data.hashrate.is_none());
    // Only the model's empty board slots.
    assert!(data.hashboards.iter().all(|b| b.hashrate.is_none()));
}

#[tokio::test]
async fn a_source_without_a_url_is_not_a_pool() {
    let miner = s19jpro();
    let mut response = json(S19JPRO_MINER);
    response["sources"] = json!([{ "name": "dummy" }]);
    let data = read(
        &miner,
        response,
        json(S19JPRO_BOARDS),
        Some(&[DataField::Pools]),
    )
    .await;

    assert!(data.pools.is_empty());
}

#[tokio::test]
async fn threads_and_chips_go_by_number_not_by_name() {
    let miner = unknown();
    let mut boards = json(DOCS_TWO_BOARDS);
    let ember = &mut boards["emberone-00-184d7fe4"]["threads"];
    // A second thread, keyed "10" so it sorts before "2" as text.
    ember["10"] = ember["0"].clone();
    ember["2"] = ember["0"].clone();
    ember["10"]["hashes_per_s"] = json!(10);
    ember["2"]["hashes_per_s"] = json!(2);
    let data = read(
        &miner,
        json(S19JPRO_MINER),
        boards,
        Some(&[DataField::Hashboards]),
    )
    .await;

    let ember: Vec<f64> = data.hashboards[1..]
        .iter()
        .map(|board| {
            board
                .expected_hashrate
                .clone()
                .unwrap()
                .as_unit(HashRateUnit::Hash)
                .value
        })
        .collect();
    assert_eq!(ember, vec![0.0, 2.0, 10.0]);
    // Chips 0 to 11, with "10" and "11" after "9".
    let positions: Vec<u16> = data.hashboards[1]
        .chips
        .iter()
        .map(|c| c.position)
        .collect();
    assert_eq!(positions, (0..12).collect::<Vec<u16>>());
}

#[tokio::test]
async fn settings_are_not_board_readings() {
    let miner = s19jpro();
    let mut boards = json(S19JPRO_BOARDS);
    // The fan target is a setting, so a higher one isn't a hotter board.
    boards["antminer-s19jpro-slot-2"]["target_pcb_temperature_c"] = json!(60.0);
    let data = read(
        &miner,
        json(S19JPRO_MINER),
        boards,
        Some(&[DataField::Hashboards]),
    )
    .await;

    let board = data.hashboards[0].board_temperature.unwrap().as_celsius();
    assert!((board - 50.0).abs() < 0.01);
}

#[tokio::test]
async fn a_faulted_board_is_not_active_even_with_its_clock_up() {
    let miner = s19jpro();
    let mut boards = json(S19JPRO_BOARDS);
    boards["antminer-s19jpro-slot-2"]["fault"] = json!("over_temperature");
    boards["antminer-s19jpro-slot-2"]["status"] = json!("faulted");
    let data = read(
        &miner,
        json(S19JPRO_MINER),
        boards,
        Some(&[DataField::Hashboards]),
    )
    .await;

    assert_eq!(data.hashboards[0].active, Some(false));
}

#[tokio::test]
async fn a_chain_without_per_chip_estimates_reports_its_clock_rate() {
    // A BM1370 chain of more than one chip can't tell its chips' nonces
    // apart, so their estimates stay at zero.
    let miner = unknown();
    let mut boards = json(DOCS_TWO_BOARDS);
    boards["emberone-00-184d7fe4"]["threads"]["0"]["hashes_per_s"] = json!(4.0e12);
    let data = read(
        &miner,
        json(S19JPRO_MINER),
        boards,
        Some(&[DataField::Hashboards]),
    )
    .await;

    assert!((terahash(&data.hashboards[1].hashrate) - 4.0).abs() < 0.001);
}
