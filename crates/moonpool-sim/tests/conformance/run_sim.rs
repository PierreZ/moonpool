//! Deterministic runner for the generic network, datagram and Unix socket
//! provider contracts.

use crate::contract_datagram::datagram_contract;
use crate::contract_network::{network_contract, readiness_contract, unix_readiness_contract};
use crate::contract_unix::unix_contract;
use crate::fixtures::SimFixtures;
use moonpool_sim::{SimProviders, SimWorld};
use std::{future::Future, net::IpAddr};

const SEED: u64 = 20_260_916;

/// Drive a provider future and simulation events together without a Tokio runtime.
fn drive<F: Future>(sim: &mut SimWorld, future: F) -> F::Output {
    sim.block_on(SEED, future)
}

#[test]
fn sim_network_contract() {
    let mut sim = SimWorld::new_with_seed(SEED);
    let ip: IpAddr = "10.0.1.1".parse().expect("valid simulation IP");
    let providers = SimProviders::new(sim.downgrade(), ip);
    drive(&mut sim, network_contract(&providers, &SimFixtures::new()));
}

/// Two datagrams of two sockets land in an order that depends on the seed, so
/// one seed is not enough.
#[test]
fn sim_datagram_contract() {
    let ip: IpAddr = "10.0.1.1".parse().expect("valid simulation IP");
    for seed in 1..=100 {
        let mut sim = SimWorld::new_with_seed(seed);
        let network = sim.network_provider(ip);
        sim.block_on(seed, datagram_contract(&network, &SimFixtures::new()));
    }
}

/// Two connections made side by side are in an order that depends on the seed,
/// so one seed is not enough.
#[test]
fn sim_unix_contract() {
    let ip: IpAddr = "10.0.1.1".parse().expect("valid simulation IP");
    for seed in 1..=100 {
        let mut sim = SimWorld::new_with_seed(seed);
        let providers = SimProviders::new(sim.downgrade(), ip);
        sim.block_on(seed, unix_contract(&providers, &SimFixtures::new()));
    }
}

#[test]
fn sim_readiness_contract() {
    let mut sim = SimWorld::new_with_seed(SEED);
    let ip: IpAddr = "10.0.1.1".parse().expect("valid simulation IP");
    let providers = SimProviders::new(sim.downgrade(), ip);
    drive(
        &mut sim,
        readiness_contract(&providers, &SimFixtures::new()),
    );
    drive(&mut sim, unix_readiness_contract(&providers));
}
