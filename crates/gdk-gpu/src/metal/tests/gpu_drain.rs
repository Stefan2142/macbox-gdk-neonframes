//! `MACBOX_DRAIN_BEFORE`'s stream command ([`Stream::drain`]) on the GPU:
//! a pass writes an indirect dispatch's records and count, and the dispatch
//! reads them after a drain, in the next command buffer.
//!
//! What these can and cannot show: with a full barrier between the writer
//! and the indirect dispatch, the dispatch already reads the written count
//! in one command buffer on this GPU
//! (`gpu_produced_indirect::gpu_written_arguments_drive_indirect_dispatch_in_one_submission`),
//! so the title's hazard is not reproduced here and these tests do not prove
//! that the drain fixes it. They show that the drain keeps the encoding
//! correct (state, residency, scratch and arguments carried into the new
//! command buffer, `:cut` and `:wait`) and that the library reports it.
//! The second test uses a stream with only a texture-only barrier between
//! the pass that writes the records and the indirect dispatch, which the
//! command list never records for a buffer moving into the indirect-argument
//! state (that gets a full barrier): such a stream reads a stale count, and
//! the drain makes it read the fresh one.

use super::{COUNT, Duration, Memory, Metal, Stream, bridge, stream};
use gdk_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};

const PRODUCER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-indirect-producer.dxil"));
const SENTINEL: u32 = 0xcafe_beef;
const SEED_WORD: usize = 0x300 / 4;
const OUTPUT_WORD: usize = 0x200 / 4;
/// A CPU-written record (one group) and count for an earlier, unrelated
/// indirect dispatch, and its own counter.
const EARLY_RECORD: u64 = 0x400;
const EARLY_COUNT: u64 = 0x410;
const EARLY_OUTPUT: u64 = 0x500;

fn pipelines(m: &Metal) -> (super::ComputePipeline, super::ComputePipeline) {
    let layout = RootLayout {
        params: vec![Param { kind: ParamKind::Uav, register: 0, space: 0, visibility: Visibility::All }],
        samplers: Vec::new(),
        flags: RootLayout::flags_for(false),
    }
    .serialize();
    let pipeline = |code| {
        let container = with_root_signature(code, &layout).expect("shader container");
        m.compute_pipeline(&container).unwrap_or_else(|e| panic!("compute pipeline: {e}"))
    };
    (pipeline(PRODUCER), pipeline(COUNT))
}

fn run(m: &Metal, list: &mut Stream) {
    let errors = m.errors();
    let serial = m.submit(list).unwrap_or_else(|word| panic!("stream rejected at word {word}"));
    assert!(m.wait(serial, Duration::from_secs(5)) >= serial, "GPU did not finish");
    assert_eq!(m.errors(), errors, "GPU command error");
}

#[test]
fn indirect_dispatch_after_a_drain_reads_the_written_count() {
    let name = "indirect_dispatch_after_a_drain_reads_the_written_count";
    let Some(m) = bridge(name) else { return };
    let (producer, consumer) = pipelines(m);
    let memory = Memory::new(1 << 16);
    let wrapped = m.wrap(memory.at, memory.len).expect("wrapped memory");
    let output = (wrapped.gpu + 0x200).to_le_bytes();
    // Records [3,1,1], [70000,70000,1] (too large: runs empty), [2,2,1],
    // [5,1,1]; the count is the seed.
    for wait in [false, true] {
        for (count, groups) in [(0, 0), (3, 7), (4, 12), (2, 3)] {
            memory.words().fill(SENTINEL);
            memory.words()[SEED_WORD] = count;
            let before = crate::drain_before::bridge_totals();
            let mut list = Stream::default();
            list.dispatch(producer.handle, producer.threads, (0, 0), &wrapped.gpu.to_le_bytes(), [1, 1, 1]);
            list.barrier();
            list.drain(wait);
            // A drain with nothing encoded since the last: nothing to commit.
            list.drain(wait);
            let command =
                stream::Indirect::Dispatch { pipeline: consumer.handle, threads: consumer.threads, heaps: (0, 0), arguments: &output };
            list.indirect(command, (wrapped.handle, 0), 16, 4, Some((wrapped.handle, 0x100)), 1 << 20);
            run(m, &mut list);
            assert_eq!(memory.words()[OUTPUT_WORD], groups, "wait {wait}, count {count}");
            let after = crate::drain_before::bridge_totals();
            assert_eq!([after[0] - before[0], after[1] - before[1]], [2, 1], "wait {wait}: drains, of them empty");
        }
    }
    m.release(wrapped.handle);
    m.release(producer.handle);
    m.release(consumer.handle);
}

#[test]
fn a_drain_stops_the_clamp_look_ahead_across_the_writer() {
    let name = "a_drain_stops_the_clamp_look_ahead_across_the_writer";
    let Some(m) = bridge(name) else { return };
    let (producer, consumer) = pipelines(m);
    let memory = Memory::new(1 << 16);
    let wrapped = m.wrap(memory.at, memory.len).expect("wrapped memory");
    let output = (wrapped.gpu + 0x200).to_le_bytes();
    let early_output = (wrapped.gpu + EARLY_OUTPUT).to_le_bytes();
    let mut seen = Vec::new();
    for drain in [false, true] {
        memory.words().fill(SENTINEL);
        memory.words()[SEED_WORD] = 4;
        memory.words()[EARLY_RECORD as usize / 4..EARLY_RECORD as usize / 4 + 3].copy_from_slice(&[1, 1, 1]);
        memory.words()[EARLY_COUNT as usize / 4] = 1;
        memory.words()[EARLY_OUTPUT as usize / 4] = 0;
        let mut list = Stream::default();
        // An earlier indirect dispatch (counted, so not the direct path): its
        // clamp gathers the clamps of the indirect dispatches after it while
        // only dispatches and texture-only barriers come between.
        let early =
            stream::Indirect::Dispatch { pipeline: consumer.handle, threads: consumer.threads, heaps: (0, 0), arguments: &early_output };
        list.indirect(early, (wrapped.handle, EARLY_RECORD), 16, 1, Some((wrapped.handle, EARLY_COUNT)), 1 << 20);
        list.dispatch(producer.handle, producer.threads, (0, 0), &wrapped.gpu.to_le_bytes(), [1, 1, 1]);
        list.barrier_no_indirect();
        if drain {
            list.drain(false);
        }
        let command =
            stream::Indirect::Dispatch { pipeline: consumer.handle, threads: consumer.threads, heaps: (0, 0), arguments: &output };
        list.indirect(command, (wrapped.handle, 0), 16, 4, Some((wrapped.handle, 0x100)), 1 << 20);
        run(m, &mut list);
        assert_eq!(memory.words()[EARLY_OUTPUT as usize / 4], 1, "drain {drain}: the earlier dispatch");
        seen.push(memory.words()[OUTPUT_WORD]);
    }
    println!("{name}: groups without the drain {}, with it {} (written count: 12)", seen[0], seen[1]);
    assert_eq!(seen[1], 12, "with the drain the dispatch reads the written records and count");
    m.release(wrapped.handle);
    m.release(producer.handle);
    m.release(consumer.handle);
}
