use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use tlink_protocol::{FailingAddress, IpBlock as IpBlockModel, RoutePlannerDetails, RoutePlannerStatus};

use crate::SourceError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    RotateOnBan,
    LoadBalance,
    NanoSwitch,
    RotatingNanoSwitch,
}

impl Strategy {
    pub fn parse(raw: &str) -> Result<Self, SourceError> {
        match raw {
            "RotateOnBan" => Ok(Self::RotateOnBan),
            "LoadBalance" => Ok(Self::LoadBalance),
            "NanoSwitch" => Ok(Self::NanoSwitch),
            "RotatingNanoSwitch" => Ok(Self::RotatingNanoSwitch),
            other => Err(SourceError::Parse(format!("unknown route planner strategy {other}"))),
        }
    }

    fn class_name(self) -> &'static str {
        match self {
            Self::RotateOnBan => "RotatingIpRoutePlanner",
            Self::LoadBalance => "BalancingIpRoutePlanner",
            Self::NanoSwitch => "NanoIpRoutePlanner",
            Self::RotatingNanoSwitch => "RotatingNanoIpRoutePlanner",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpBlock {
    base:   u128,
    prefix: u8,
    v6:     bool,
}

impl IpBlock {
    pub fn parse(cidr: &str) -> Result<Self, SourceError> {
        let (address, prefix) = cidr.split_once('/').ok_or_else(|| SourceError::Parse(format!("bad ip block {cidr}")))?;
        let address: IpAddr   = address.parse().map_err(|_| SourceError::Parse(format!("bad ip block {cidr}")))?;
        let prefix: u8        = prefix.parse().map_err(|_| SourceError::Parse(format!("bad ip block {cidr}")))?;

        let (raw, bits, v6) = match address {
            IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32u8, false),
            IpAddr::V6(v6) => (u128::from(v6), 128u8, true),
        };

        if prefix > bits {
            return Err(SourceError::Parse(format!("bad prefix in {cidr}")));
        }

        let host_bits = bits - prefix;
        let mask      = if host_bits == 128 { 0 } else { !((1u128 << host_bits) - 1) };
        Ok(Self { base: raw & mask, prefix, v6 })
    }

    fn host_bits(&self) -> u8 {
        if self.v6 { 128 - self.prefix } else { 32 - self.prefix }
    }

    pub fn size(&self) -> u128 {
        let bits = self.host_bits();

        if bits >= 127 {
            return u128::MAX;
        }

        1u128 << bits
    }

    fn address(&self, offset: u128) -> IpAddr {
        let raw = self.base + offset % self.size();

        if self.v6 {
            IpAddr::V6(Ipv6Addr::from(raw))
        } else {
            IpAddr::V4(Ipv4Addr::from(raw as u32))
        }
    }
}

#[derive(Debug, Clone)]
pub struct RoutePlannerConfig {
    pub strategy:             Strategy,
    pub blocks:               Vec<IpBlock>,
    pub excluded:             HashSet<IpAddr>,
    pub search_triggers_fail: bool,
    pub retry_limit:          i32,
}

pub struct RoutePlanner {
    config:       RoutePlannerConfig,
    failing:      Mutex<HashMap<IpAddr, u64>>,
    index:        AtomicU64,
    block_index:  AtomicU64,
    current:      Mutex<Option<IpAddr>>,
    started:      Instant,
}

impl RoutePlanner {
    pub fn new(config: RoutePlannerConfig) -> Result<Self, SourceError> {
        if config.blocks.is_empty() {
            return Err(SourceError::Parse("route planner needs at least one ip block".into()));
        }

        Ok(Self {
            config,
            failing:     Mutex::new(HashMap::new()),
            index:       AtomicU64::new(0),
            block_index: AtomicU64::new(0),
            current:     Mutex::new(None),
            started:     Instant::now(),
        })
    }

    pub fn search_triggers_fail(&self) -> bool {
        self.config.search_triggers_fail
    }

    pub fn retry_limit(&self) -> i32 {
        self.config.retry_limit
    }

    pub fn max_retries(&self) -> Option<u32> {
        match self.config.retry_limit {
            limit if limit < 0 => Some(1),
            0 => None,
            limit => Some(limit as u32),
        }
    }

    pub fn should_retry(&self, address: IpAddr, retries: u32, is_search: bool) -> bool {
        if is_search && !self.config.search_triggers_fail {
            return false;
        }

        self.mark_failing(address);
        self.max_retries().is_none_or(|limit| retries < limit)
    }

    fn usable(&self, address: &IpAddr) -> bool {
        !self.config.excluded.contains(address) && !self.failing.lock().contains_key(address)
    }

    fn block(&self) -> &IpBlock {
        let index = self.block_index.load(Ordering::Relaxed) as usize % self.config.blocks.len();
        &self.config.blocks[index]
    }

    pub fn next_address(&self) -> Option<IpAddr> {
        let block = *self.block();

        for _ in 0..64 {
            let candidate = match self.config.strategy {
                Strategy::RotateOnBan => {
                    if let Some(current) = *self.current.lock()
                        && self.usable(&current)
                    {
                        return Some(current);
                    }

                    block.address(u128::from(self.index.fetch_add(1, Ordering::Relaxed)))
                }
                Strategy::LoadBalance => block.address(rand::random::<u128>()),
                Strategy::NanoSwitch | Strategy::RotatingNanoSwitch => {
                    let nanos = self.started.elapsed().as_nanos();
                    block.address(nanos.wrapping_add(u128::from(self.index.fetch_add(1, Ordering::Relaxed))))
                }
            };

            if self.usable(&candidate) {
                *self.current.lock() = Some(candidate);
                return Some(candidate);
            }
        }

        None
    }

    pub fn mark_failing(&self, address: IpAddr) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("system clock is before the unix epoch").as_millis() as u64;
        self.failing.lock().insert(address, now);

        if self.config.strategy == Strategy::RotatingNanoSwitch {
            self.block_index.fetch_add(1, Ordering::Relaxed);
        }

        let mut current = self.current.lock();

        if *current == Some(address) {
            *current = None;
        }
    }

    pub fn free_address(&self, address: IpAddr) {
        self.failing.lock().remove(&address);
    }

    pub fn free_all(&self) {
        self.failing.lock().clear();
    }

    pub fn status(&self) -> RoutePlannerStatus {
        let block   = self.block();
        let failing = self
            .failing
            .lock()
            .iter()
            .map(|(address, timestamp)| FailingAddress {
                failing_address:   address.to_string(),
                failing_timestamp: *timestamp,
                failing_time:      timestamp.to_string(),
            })
            .collect();

        let current = self.current.lock().map(|address| address.to_string());
        let index   = self.index.load(Ordering::Relaxed).to_string();

        let mut details = RoutePlannerDetails {
            ip_block: IpBlockModel {
                kind: if block.v6 { "Inet6Address".into() } else { "Inet4Address".into() },
                size: block.size().to_string(),
            },
            failing_addresses:     failing,
            rotate_index:          None,
            ip_index:              None,
            current_address:       None,
            current_address_index: None,
            block_index:           None,
        };

        match self.config.strategy {
            Strategy::RotateOnBan => {
                details.rotate_index    = Some(index.clone());
                details.ip_index        = Some(index);
                details.current_address = current;
            }
            Strategy::NanoSwitch => details.current_address_index = Some(index),
            Strategy::RotatingNanoSwitch => {
                details.current_address_index = Some(index);
                details.block_index           = Some(self.block_index.load(Ordering::Relaxed).to_string());
            }
            Strategy::LoadBalance => {}
        }

        RoutePlannerStatus { class: self.config.strategy.class_name().into(), details }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planner(strategy: Strategy) -> RoutePlanner {
        RoutePlanner::new(RoutePlannerConfig {
            strategy,
            blocks:               vec![IpBlock::parse("2001:db8::/64").unwrap()],
            excluded:             HashSet::new(),
            search_triggers_fail: true,
            retry_limit:          -1,
        })
        .unwrap()
    }

    #[test]
    fn rotate_on_ban_keeps_address_until_marked() {
        let planner = planner(Strategy::RotateOnBan);
        let first   = planner.next_address().unwrap();
        assert_eq!(planner.next_address(), Some(first));
        planner.mark_failing(first);
        let second = planner.next_address().unwrap();
        assert_ne!(first, second);
        assert_eq!(planner.status().details.failing_addresses.len(), 1);
        planner.free_all();
        assert!(planner.status().details.failing_addresses.is_empty());
    }

    #[test]
    fn block_addresses_stay_inside_block() {
        let block = IpBlock::parse("10.0.0.0/30").unwrap();
        assert_eq!(block.size(), 4);
        assert_eq!(block.address(5), "10.0.0.1".parse::<IpAddr>().unwrap());
    }

    fn simulate_429s(planner: &RoutePlanner, is_search: bool) -> Vec<IpAddr> {
        let mut tried   = Vec::new();
        let mut retries = 0u32;

        while let Some(address) = planner.next_address() {
            tried.push(address);

            if !planner.should_retry(address, retries, is_search) {
                break;
            }

            retries += 1;
        }

        tried
    }

    fn small_planner(retry_limit: i32, search_triggers_fail: bool) -> RoutePlanner {
        RoutePlanner::new(RoutePlannerConfig {
            strategy:             Strategy::RotateOnBan,
            blocks:               vec![IpBlock::parse("10.0.0.0/30").unwrap()],
            excluded:             HashSet::new(),
            search_triggers_fail,
            retry_limit,
        })
        .unwrap()
    }

    #[test]
    fn retry_limit_negative_one_retries_once() {
        let planner = small_planner(-1, true);
        let tried   = simulate_429s(&planner, false);
        assert_eq!(tried.len(), 2);
        assert_ne!(tried[0], tried[1]);
        assert_eq!(planner.status().details.failing_addresses.len(), 2);
    }

    #[test]
    fn retry_limit_zero_retries_until_exhausted() {
        let planner = small_planner(0, true);
        let tried   = simulate_429s(&planner, false);
        assert_eq!(tried.len(), 4);
        assert_eq!(planner.next_address(), None);
        assert_eq!(planner.status().details.failing_addresses.len(), 4);
    }

    #[test]
    fn retry_limit_positive_retries_n_times() {
        let planner = small_planner(2, true);
        let tried   = simulate_429s(&planner, false);
        assert_eq!(tried.len(), 3);
        assert_eq!(planner.status().details.failing_addresses.len(), 3);
    }

    #[test]
    fn search_does_not_mark_failing_when_disabled() {
        let planner = small_planner(2, false);
        let tried   = simulate_429s(&planner, true);
        assert_eq!(tried.len(), 1);
        assert!(planner.status().details.failing_addresses.is_empty());
    }
}
