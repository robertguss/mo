#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::{self, Command};

use mo_def::limits::{MO_LIMIT_SIMULATION_TICKS, MO_TIME_MAX_US};
use mo_heap::Heap;
use mo_vm::actor_core::ServiceStatus;
use mo_vm::actor_sim::{Simulation, SimulationFailure, SimulationOutcome, SimulationSent};
use mo_vm::{Image, Limits};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn simulation_clock_stays_at_the_last_visited_deadline_on_failure() -> Result<(), Box<dyn Error>> {
    let path = std::env::temp_dir().join(format!("mo-simulation-contract-{}", process::id()));
    fs::create_dir(&path)?;
    let dir = TempDir(path);
    fs::write(
        dir.0.join("main.mo"),
        r#"module Main

durable actor Main
  state Int = 0
  calls snapshot
  every 1.second tick
end

fn snapshot(state: Int, _now: Time) : Bool
  state == 1
end

fn tick(state: Int, _now: Time) : Int
  if state == 0: 1 else: stop "scheduled failure"
end

fn main() : Int
  0
end
"#,
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_mo"))
        .current_dir(&dir.0)
        .args(["emit", "main.mo", "-o", "main.mo.bc"])
        .output()?;
    assert!(
        output.status.success(),
        "mo emit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let file = mo_bytecode::load(&fs::read(dir.0.join("main.mo.bc"))?)?;
    let limits = Limits::default();
    let heap = Heap::new(limits.heap_size);
    let image = Image::init(file, limits).map_err(|error| format!("{:?}", error.1))?;
    let mut sim = Simulation::new(&image, 0, 0).ok_or("could not open simulation store")?;
    let mut unexpected = Vec::new();
    let mut unexpected_failure = |failure: &SimulationFailure| {
        unexpected.push(failure.clone());
        false
    };

    assert_eq!(sim.open(&mut unexpected_failure), SimulationOutcome::Ok);
    assert_eq!(sim.drain(&mut unexpected_failure), SimulationOutcome::Ok);

    for invalid in [-1, MO_TIME_MAX_US + 1] {
        assert_eq!(sim.firings(invalid), None);
        assert_eq!(
            sim.advance(&mut unexpected_failure, invalid),
            (SimulationOutcome::Duration, 0)
        );
    }

    const SECOND_US: i64 = 1_000_000;
    let excess = MO_LIMIT_SIMULATION_TICKS + 1;
    let duration = i64::try_from(excess)? * SECOND_US;
    assert_eq!(sim.firings(duration), Some(excess));
    assert_eq!(
        sim.advance(&mut unexpected_failure, duration),
        (SimulationOutcome::Ticks, excess)
    );
    assert_eq!(sim.now(), 0);

    let mut stop_at_failure = |failure: &SimulationFailure| {
        assert_eq!(failure.status, ServiceStatus::Defect);
        assert_eq!(failure.now, SECOND_US);
        let detail = failure.defect.as_ref().and_then(|d| d.detail.as_deref());
        assert_eq!(detail, Some("scheduled failure"));
        false
    };
    assert_eq!(
        sim.advance(&mut stop_at_failure, 2 * SECOND_US),
        (SimulationOutcome::Stopped, 2)
    );
    assert_eq!(sim.now(), SECOND_US);
    let (sent, reply) = sim.send(&mut unexpected_failure, &heap, 0, &[]);
    assert_eq!(sent, SimulationSent::Replied);
    assert_eq!(reply.reply.map(|value| value.as_bool()), Some(true));

    sim.crash();
    assert_eq!(sim.firings(2 * SECOND_US), Some(0));
    assert_eq!(
        sim.advance(&mut unexpected_failure, 2 * SECOND_US),
        (SimulationOutcome::Ok, 0)
    );
    assert_eq!(sim.now(), 3 * SECOND_US);
    assert_eq!(
        sim.send(&mut unexpected_failure, &heap, 0, &[]).0,
        SimulationSent::Down
    );
    assert!(unexpected.is_empty(), "unexpected failures: {unexpected:?}");
    Ok(())
}
