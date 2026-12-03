//! The faults that the transfer can show: each one of `STRIKES` strikes in
//! the first seeds, and the run that `find` gives holds the proof.

use moonpool_wasm_demo::engine::{NETWORK_FAULTS, STORAGE_FAULTS};
use moonpool_wasm_demo::strike::{FindConfig, STRIKES, Surface, find, find_json};
use moonpool_wasm_demo::{RunConfig, run};

#[test]
fn each_fault_of_the_list_strikes_and_the_run_holds_the_proof() {
    for strike in STRIKES {
        let found = find(&FindConfig {
            fault: strike.fault.into(),
            ..FindConfig::default()
        })
        .expect("a fault of the list");
        let run = found
            .run
            .unwrap_or_else(|| panic!("{}: no seed of {} shows it", strike.fault, found.seeds));
        let proof = strike.struck(&run).expect("the run holds the proof");
        assert_eq!(Some(proof.seq), found.struck);
        assert_eq!(run.config, strike.config(run.config.seed, false));
        // The fault is a fault of the simulator: the fixed bank stays correct.
        assert!(
            run.report.passed,
            "{}: {:?}",
            strike.fault, run.report.violations
        );
        println!(
            "{}: seed {} after {} seeds, {}",
            strike.fault, run.config.seed, found.seeds, proof.kind
        );
    }
}

#[test]
fn a_surface_names_a_family_of_the_engine() {
    for strike in STRIKES {
        match strike.surface {
            Surface::Network(name) => {
                assert!(NETWORK_FAULTS.iter().any(|(n, _)| *n == name), "{name}");
            }
            Surface::Storage(name) | Surface::StorageAtCrash(name) => {
                assert!(STORAGE_FAULTS.iter().any(|(n, _)| *n == name), "{name}");
            }
            Surface::Reboots => {}
        }
    }
}

#[test]
fn a_search_stops_at_its_cap_and_refuses_an_unknown_fault() {
    let none = find(&FindConfig {
        fault: "BitFlip".into(),
        max_seeds: 0,
        ..FindConfig::default()
    })
    .expect("a fault of the list");
    assert_eq!(
        (none.seeds, none.struck, none.run.is_none()),
        (0, None, true)
    );
    assert!(find_json(r#"{"fault": "Meteor"}"#).contains("cannot show the fault"));
    assert!(find_json(r#"{"fault": "Clog", "seeds": 3}"#).contains("bad config"));
}

/// A proof must be able to refuse: with the family of a fault off and the
/// rest of its surface on, no seed shows the proof of that fault.
#[test]
fn with_its_family_off_no_run_holds_the_proof_of_a_fault() {
    for strike in STRIKES {
        let off = |seed| {
            let on = strike.config(seed, false);
            RunConfig {
                network_faults: on.network_faults.map(|_| Vec::new()),
                storage_faults: on.storage_faults.map(|_| Vec::new()),
                ..on
            }
        };
        // The two reboot kinds have no family of their own: reboots are on
        // or off as a whole.
        if strike.surface == Surface::Reboots {
            continue;
        }
        for seed in 1..=100 {
            let quiet = run(&off(seed)).expect("valid config");
            assert!(
                strike.struck(&quiet).is_none(),
                "{}: seed {seed} shows its proof with the family off",
                strike.fault
            );
        }
    }
}
