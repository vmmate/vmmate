//! GPU draw cost (docs/designs/gpu-draw-cost.md): cuts of the executor's
//! per-draw CPU cost, each exact (it changes no command Metal sees), default on with the kill
//! switch `VMMATE_GPU_DRAWCOST`: unset, empty, `1` or `all` turns every cut on, `0` every cut
//! off, else a comma list of the cut names to keep on (an unknown name turns nothing on).

use std::sync::OnceLock;

/// One cut, named by its value in the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cut {
    /// ER1's tracker notes only the bindings changed since the previous draw
    /// (`vmmate_gpucmd::resume::Tracker::with_incremental`).
    Er1,
    /// The pipeline cache's maps hash their `pipeline::Key` with a multiply-rotate hasher
    /// instead of SipHash (`pipeline::KeyBuild`).
    PipeHash,
    /// MTLBuffers the buffer pool lets go are released on a utility-QoS thread, not the
    /// executor's (`pool::let_go`).
    Release,
    /// A pipeline change whose key is already built looks it up once
    /// (`PipelineCache::cached`), not once per first-use check (`Executor::update_pipeline`).
    PipeOnce,
    /// ER1's tracker keeps its bindings in per-table arrays and its id maps in hash maps, not
    /// B-trees (`vmmate_gpucmd::resume::Tracker::with_cuts`).
    Er1Flat,
}

impl Cut {
    const ALL: [Cut; 5] = [
        Cut::Er1,
        Cut::PipeHash,
        Cut::Release,
        Cut::PipeOnce,
        Cut::Er1Flat,
    ];

    fn name(self) -> &'static str {
        match self {
            Cut::Er1 => "er1",
            Cut::PipeHash => "pipehash",
            Cut::Release => "release",
            Cut::PipeOnce => "pipeonce",
            Cut::Er1Flat => "er1flat",
        }
    }

    fn bit(self) -> u32 {
        1 << self as u32
    }
}

/// The cuts `v` turns on, as bits.
fn parse(v: Option<&str>) -> u32 {
    let v = v.map(str::trim).unwrap_or("");
    if v.is_empty() || v == "1" || v == "all" {
        return Cut::ALL.iter().fold(0, |m, c| m | c.bit());
    }
    v.split(',')
        .filter_map(|w| Cut::ALL.into_iter().find(|c| c.name() == w.trim()))
        .fold(0, |m, c| m | c.bit())
}

/// Whether cut `c` is on in this process (`VMMATE_GPU_DRAWCOST`, read once).
pub(crate) fn on(c: Cut) -> bool {
    static MASK: OnceLock<u32> = OnceLock::new();
    let mask = *MASK.get_or_init(|| {
        let m = parse(vmmate_brand::var("VMMATE_GPU_DRAWCOST").ok().as_deref());
        if m != 0 {
            let names: Vec<&str> = Cut::ALL
                .iter()
                .filter(|c| m & c.bit() != 0)
                .map(|c| c.name())
                .collect();
            eprintln!("vmmate-gpu: drawcost: on: {}", names.join(","));
        }
        m
    });
    mask & c.bit() != 0
}

#[cfg(test)]
mod tests {
    use super::{Cut, parse};

    #[test]
    fn on_unless_switched_off() {
        let (er1, hash, rel) = (Cut::Er1.bit(), Cut::PipeHash.bit(), Cut::Release.bit());
        let (once, flat) = (Cut::PipeOnce.bit(), Cut::Er1Flat.bit());
        let all = er1 | hash | rel | once | flat;
        assert_eq!(parse(None), all);
        assert_eq!(parse(Some("")), all);
        assert_eq!(parse(Some(" ")), all);
        assert_eq!(parse(Some("0")), 0);
        assert_eq!(parse(Some("yes")), 0);
        assert_eq!(parse(Some("1")), all);
        assert_eq!(parse(Some("all")), all);
        assert_eq!(parse(Some("release")), rel);
        assert_eq!(parse(Some("er1")), er1);
        assert_eq!(parse(Some(" er1 , nothing")), er1);
        assert_eq!(parse(Some("pipehash,er1")), er1 | hash);
        assert_eq!(parse(Some("pipeonce")), once);
        assert_eq!(parse(Some("er1flat")), flat);
        assert_eq!(parse(Some("er1,er1flat")), er1 | flat);
    }
}
