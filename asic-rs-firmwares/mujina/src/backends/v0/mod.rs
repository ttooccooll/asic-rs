//! Mujina API v0.
//!
//! `GET /api/v0/miner` gives the totals: hashrate, uptime, shares, the
//! paused flag and the job sources. `GET /api/v0/boards` gives each
//! board's readings, nested as Mujina's systree has them: per board its
//! `model`, `status`, `fault`, board sensors such as
//! `pcb_left_temperature_c`, `fans/<n>`, `regulators/<name>` and
//! `threads/<n>`, and per thread its `chips/<n>`.

use std::{collections::HashMap, net::IpAddr, time::Duration};

use asic_rs_core::{
    config::collector::{ConfigCollector, ConfigField, ConfigLocation},
    data::{
        board::{BoardData, ChipData, MinerControlBoard},
        collector::{
            DataCollector, DataExtensions, DataExtractor, DataField, DataLocation, get_by_pointer,
        },
        command::MinerCommand,
        device::{DeviceInfo, HashAlgorithm},
        fan::FanData,
        hashrate::{HashRate, HashRateUnit},
        message::MinerMessage,
        operating_state::OperatingState,
        pool::{PoolData, PoolGroupData, PoolURL},
    },
    traits::{miner::*, model::MinerModel},
};
use async_trait::async_trait;
use measurements::{AngularVelocity, Power, Temperature, Voltage};
use serde_json::Value;

pub use web::MujinaWebAPI;

use crate::firmware::{MUJINA_API_PORT, MujinaFirmware};

mod web;

#[derive(Debug)]
pub struct MujinaV0 {
    ip: IpAddr,
    web: MujinaWebAPI,
    device_info: DeviceInfo,
}

impl MujinaV0 {
    pub fn new(ip: IpAddr, model: impl MinerModel) -> Self {
        MujinaV0 {
            ip,
            web: MujinaWebAPI::new(ip, MUJINA_API_PORT),
            device_info: DeviceInfo::new(model, MujinaFirmware::default(), HashAlgorithm::SHA256),
        }
    }
}

#[async_trait]
impl APIClient for MujinaV0 {
    async fn get_api_result(&self, command: &MinerCommand<&'_ str>) -> anyhow::Result<Value> {
        match command {
            MinerCommand::WebAPI { .. } => self.web.get_api_result(command).await,
            _ => Err(anyhow::anyhow!(
                "Unsupported command type for {} API",
                MujinaFirmware::default()
            )),
        }
    }
}

impl GetConfigsLocations for MujinaV0 {
    fn get_configs_locations(&self, _data_field: ConfigField) -> Vec<ConfigLocation> {
        vec![]
    }
}

impl CollectConfigs for MujinaV0 {
    fn get_config_collector(&self) -> ConfigCollector<'_> {
        ConfigCollector::new(self)
    }
}

impl GetDataLocations for MujinaV0 {
    fn get_locations(&self, data_field: DataField) -> Vec<DataLocation> {
        const WEB_MINER: MinerCommand = MinerCommand::WebAPI {
            command: "miner",
            parameters: None,
        };
        const WEB_BOARDS: MinerCommand = MinerCommand::WebAPI {
            command: "boards",
            parameters: None,
        };

        let (command, pointer) = match data_field {
            DataField::Hashrate => (WEB_MINER, "/hashrate"),
            DataField::Uptime => (WEB_MINER, "/uptime_secs"),
            DataField::OperatingState | DataField::IsMining => (WEB_MINER, "/paused"),
            DataField::Pools => (WEB_MINER, "/sources"),
            DataField::Hashboards
            | DataField::ExpectedHashrate
            | DataField::Fans
            | DataField::Wattage => (WEB_BOARDS, ""),
            _ => return vec![],
        };
        vec![(
            command,
            DataExtractor {
                func: get_by_pointer,
                key: Some(pointer),
                tag: None,
            },
        )]
    }
}

/// The members of a systree branch in order: numeric keys ("0", "1",
/// "10") by number, other keys by name.
fn members(branch: Option<&Value>) -> Vec<(&str, &Value)> {
    let mut members: Vec<(&str, &Value)> = branch
        .and_then(Value::as_object)
        .map(|map| map.iter().map(|(k, v)| (k.as_str(), v)).collect())
        .unwrap_or_default();
    members.sort_by_key(|(key, _)| (key.parse::<u64>().ok(), key.to_string()));
    members
}

fn as_hashrate(hashes_per_s: f64) -> HashRate {
    HashRate {
        value: hashes_per_s,
        unit: HashRateUnit::Hash,
        algo: HashAlgorithm::SHA256,
    }
    .as_default_unit()
}

impl GetIP for MujinaV0 {
    fn get_ip(&self) -> IpAddr {
        self.ip
    }
}

impl GetDeviceInfo for MujinaV0 {
    fn get_device_info(&self) -> DeviceInfo {
        self.device_info.clone()
    }
}

impl CollectData for MujinaV0 {
    fn get_collector(&self) -> DataCollector<'_> {
        DataCollector::new(self)
    }
}

impl GetMAC for MujinaV0 {}

impl GetSerialNumber for MujinaV0 {}

impl GetHostname for MujinaV0 {}

impl GetApiVersion for MujinaV0 {
    fn parse_api_version(&self, _data: &HashMap<DataField, Value>) -> Option<String> {
        Some("v0".to_string())
    }
}

impl GetFirmwareVersion for MujinaV0 {}

impl GetControlBoardVersion for MujinaV0 {
    fn parse_control_board_version(
        &self,
        _data: &HashMap<DataField, Value>,
    ) -> Option<MinerControlBoard> {
        None
    }
}

impl GetHashboards for MujinaV0 {
    fn parse_hashboards(&self, data: &HashMap<DataField, Value>) -> Vec<BoardData> {
        let hardware = &self.device_info.hardware;
        let mut hashboards: Vec<BoardData> = Vec::new();

        // Each hash thread is a hashboard: one per board on a Bitaxe or an
        // EmberOne, one per chain where a board drives several.
        for (_, board) in members(data.get(&DataField::Hashboards)) {
            let board_fault = board.get("fault").is_some_and(|f| !f.is_null());

            // Board sensors are the board's own readings whose names end
            // in "_temperature_c", such as pcb_left_temperature_c. Names
            // starting with "target_" are settings, not readings.
            let board_temp = board
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(name, _)| {
                    name.ends_with("_temperature_c") && !name.starts_with("target_")
                })
                .filter_map(|(_, value)| value.as_f64())
                .reduce(f64::max);

            // The core rail's voltage, or the supply's on a board whose
            // chips run straight off it.
            let voltage = board
                .pointer("/regulators/core/voltage_v")
                .and_then(Value::as_f64)
                .or_else(|| board.get("input_voltage_v").and_then(Value::as_f64));

            for (_, thread) in members(board.get("threads")) {
                let position = hashboards.len() as u8;
                let mut hashboard =
                    BoardData::new(position, hardware.chips_for_board(position.into()));

                // The thread's own rate comes from its clock. The chips'
                // estimates come from the nonces they returned over the
                // last five minutes, so their sum is the measured rate.
                // A chain whose chips' nonces can't be told apart, such as
                // several BM1370s, leaves them at zero and keeps the clock's.
                let expected = thread.get("hashes_per_s").and_then(Value::as_f64);
                let chips = members(thread.get("chips"));
                let measured: Option<f64> = chips
                    .iter()
                    .filter_map(|(_, chip)| chip.get("estimated_hashes_per_s"))
                    .filter_map(Value::as_f64)
                    .reduce(|a, b| a + b)
                    .filter(|sum| *sum > 0.0);
                hashboard.expected_hashrate = expected.map(as_hashrate);
                hashboard.hashrate = measured.or(expected).map(as_hashrate);

                let thread_fault = thread.get("fault").is_some_and(|f| !f.is_null());
                let present = thread.get("status").and_then(Value::as_str) == Some("present");
                hashboard.active =
                    Some(present && !board_fault && !thread_fault && expected.unwrap_or(0.0) > 0.0);

                let mut chip_temps: Vec<f64> = Vec::new();
                for (index, chip) in &chips {
                    let nonces = chip.get("nonces").and_then(Value::as_u64);
                    let temperature = chip.get("temperature_c").and_then(Value::as_f64);
                    chip_temps.extend(temperature);
                    hashboard.chips.push(ChipData {
                        position: index.parse().unwrap_or(hashboard.chips.len() as u16),
                        hashrate: chip
                            .get("estimated_hashes_per_s")
                            .and_then(Value::as_f64)
                            .map(as_hashrate),
                        temperature: temperature.map(Temperature::from_celsius),
                        voltage: None,
                        frequency: None,
                        tuned: None,
                        working: nonces.map(|n| n > 0),
                    });
                }
                if !chips.is_empty() {
                    hashboard.working_chips = Some(
                        hashboard
                            .chips
                            .iter()
                            .filter(|chip| chip.working == Some(true))
                            .count() as u16,
                    );
                }
                hashboard.inlet_chip_temperature = chip_temps
                    .iter()
                    .copied()
                    .reduce(f64::min)
                    .map(Temperature::from_celsius);
                hashboard.outlet_chip_temperature = chip_temps
                    .iter()
                    .copied()
                    .reduce(f64::max)
                    .map(Temperature::from_celsius);
                hashboard.board_temperature = board_temp.map(Temperature::from_celsius);
                hashboard.voltage = voltage.map(Voltage::from_volts);
                hashboards.push(hashboard);
            }
        }

        // Keep the model's board count, as other backends do, so a board
        // that did not come up still shows as missing.
        let expected = usize::from(hardware.board_count().unwrap_or(0));
        while hashboards.len() < expected {
            let position = hashboards.len() as u8;
            hashboards.push(BoardData::new(
                position,
                hardware.chips_for_board(position.into()),
            ));
        }

        hashboards
    }
}

impl GetHashrate for MujinaV0 {
    fn parse_hashrate(&self, data: &HashMap<DataField, Value>) -> Option<HashRate> {
        data.extract_map::<f64, _>(DataField::Hashrate, as_hashrate)
    }
}

impl GetExpectedHashrate for MujinaV0 {
    fn parse_expected_hashrate(&self, data: &HashMap<DataField, Value>) -> Option<HashRate> {
        // What the threads' clocks give, summed over every board.
        members(data.get(&DataField::ExpectedHashrate))
            .into_iter()
            .flat_map(|(_, board)| members(board.get("threads")))
            .filter_map(|(_, thread)| thread.get("hashes_per_s").and_then(Value::as_f64))
            .reduce(|a, b| a + b)
            .map(as_hashrate)
    }
}

impl GetFans for MujinaV0 {
    fn parse_fans(&self, data: &HashMap<DataField, Value>) -> Vec<FanData> {
        // Fans in board order. A fan whose speed isn't read, such as on an
        // S19j Pro, still takes a position.
        let mut fans: Vec<FanData> = Vec::new();
        for (_, board) in members(data.get(&DataField::Fans)) {
            for (_, fan) in members(board.get("fans")) {
                let rpm = fan.get("rpm").and_then(Value::as_f64);
                fans.push(FanData {
                    position: fans.len() as i16,
                    rpm: rpm.map(AngularVelocity::from_rpm),
                });
            }
        }
        fans
    }
}

impl GetPsuFans for MujinaV0 {}
impl GetPsus for MujinaV0 {}
impl GetFluidTemperature for MujinaV0 {}

impl GetWattage for MujinaV0 {
    fn parse_wattage(&self, data: &HashMap<DataField, Value>) -> Option<Power> {
        // The power the regulators measure. That's the chips' rails, which
        // read below the power drawn at the wall, and nothing on a board
        // that measures none, such as an S19j Pro on a fixed supply.
        members(data.get(&DataField::Wattage))
            .into_iter()
            .flat_map(|(_, board)| members(board.get("regulators")))
            .filter_map(|(_, regulator)| regulator.get("power_w").and_then(Value::as_f64))
            .reduce(|a, b| a + b)
            .map(Power::from_watts)
    }
}

impl GetTuningTarget for MujinaV0 {}
impl GetScaledTuningTarget for MujinaV0 {}
impl GetTuningCapabilities for MujinaV0 {}
impl GetLightFlashing for MujinaV0 {}

impl GetMessages for MujinaV0 {
    fn parse_messages(&self, _data: &HashMap<DataField, Value>) -> Vec<MinerMessage> {
        vec![]
    }
}

impl GetUptime for MujinaV0 {
    fn parse_uptime(&self, data: &HashMap<DataField, Value>) -> Option<Duration> {
        data.extract_map::<u64, _>(DataField::Uptime, Duration::from_secs)
    }
}

impl GetBestShare for MujinaV0 {}
impl GetSessionBestShare for MujinaV0 {}

impl GetOperatingState for MujinaV0 {
    fn parse_operating_state(&self, data: &HashMap<DataField, Value>) -> Option<OperatingState> {
        let paused = data.get(&DataField::OperatingState)?.as_bool()?;
        if paused {
            Some(OperatingState::Paused {})
        } else {
            Some(OperatingState::Mining {})
        }
    }
}

impl GetDevFeeConnected for MujinaV0 {
    // [unsupported(get_devfee_connected)]: Mujina has no developer fee.
}

impl GetIsMining for MujinaV0 {
    fn parse_is_mining(&self, data: &HashMap<DataField, Value>) -> bool {
        data.get(&DataField::IsMining)
            .and_then(Value::as_bool)
            .is_some_and(|paused| !paused)
    }
}

impl GetPools for MujinaV0 {
    fn parse_pools(&self, data: &HashMap<DataField, Value>) -> Vec<PoolGroupData> {
        let Some(sources) = data.get(&DataField::Pools).and_then(Value::as_array) else {
            return vec![];
        };

        let mut pools: Vec<PoolData> = Vec::new();
        for source in sources {
            // Mujina's built-in test source has no URL and is not a pool.
            let Some(url) = source.get("url").and_then(Value::as_str) else {
                continue;
            };
            pools.push(PoolData {
                position: Some(pools.len() as u16),
                url: Some(PoolURL::from(url.to_string())),
                accepted_shares: None,
                rejected_shares: None,
                last_share_time: None,
                active: None,
                alive: None,
                user: None,
            });
        }

        if pools.is_empty() {
            return vec![];
        }
        vec![PoolGroupData {
            name: String::new(),
            quota: 1,
            pools,
        }]
    }
}

#[async_trait]
impl SetFaultLight for MujinaV0 {
    fn supports_set_fault_light(&self) -> bool {
        false
    }
}

#[async_trait]
impl SetPowerLimit for MujinaV0 {
    fn supports_set_power_limit(&self) -> bool {
        false
    }
}

#[async_trait]
impl SupportsPoolsConfig for MujinaV0 {
    fn supports_pools_config(&self) -> bool {
        false
    }
}

#[async_trait]
impl Restart for MujinaV0 {
    fn supports_restart(&self) -> bool {
        false
    }
}

#[async_trait]
impl Pause for MujinaV0 {
    // PATCH /api/v0/miner accepts `paused` and reports it back, but Mujina
    // does not stop hashing on it yet.
    fn supports_pause(&self) -> bool {
        false
    }
}

#[async_trait]
impl Resume for MujinaV0 {
    fn supports_resume(&self) -> bool {
        false
    }
}

impl ChangePassword for MujinaV0 {
    // [unsupported(change_password)]: The API has no authentication.
    fn supports_change_password(&self) -> bool {
        false
    }
}

impl ReadLogs for MujinaV0 {
    fn supports_read_logs(&self) -> bool {
        false
    }
}

impl FactoryReset for MujinaV0 {
    fn supports_factory_reset(&self) -> bool {
        false
    }
}

impl RestartMining for MujinaV0 {}
impl RestoreStockOs for MujinaV0 {}

#[async_trait]
impl SupportsScalingConfig for MujinaV0 {
    fn supports_scaling_config(&self) -> bool {
        false
    }
}

#[async_trait]
impl UpgradeFirmware for MujinaV0 {}

impl HasAuth for MujinaV0 {}
impl SupportsTimezoneConfig for MujinaV0 {}
impl HasDefaultAuth for MujinaV0 {}

impl Validate for MujinaV0 {
    type Firmware = MujinaFirmware;

    fn validate(_version: Option<&semver::Version>) -> bool {
        true
    }
}

#[async_trait]
impl SupportsTuningConfig for MujinaV0 {
    fn supports_tuning_config(&self) -> bool {
        false
    }
}

#[async_trait]
impl SupportsFanConfig for MujinaV0 {
    fn supports_fan_config(&self) -> bool {
        false
    }
}

impl SupportsTemperatureConfig for MujinaV0 {}
impl GetTuningPercent for MujinaV0 {}
impl SetHashboardsEnabled for MujinaV0 {}
impl SetTuningPercent for MujinaV0 {}
impl SupportsPresets for MujinaV0 {}
