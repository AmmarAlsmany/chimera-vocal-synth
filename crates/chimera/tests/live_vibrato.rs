//! #168: a vibrato depth changed while a note is held reaches that note, not just the next one.
use chimera::control::singer::Singer;
use chimera::engine::Engine;

/// The spread (cents, max − min) of the pitch over the next second.
fn pitch_spread(e: &mut Engine) -> f64 {
    let mut buf = vec![0f32; 48000];
    for block in buf.chunks_mut(128) {
        e.render(block);
    }
    let hz: Vec<f64> = buf
        .windows(1536)
        .step_by(480)
        .map(|w| {
            let frame: Vec<f64> = w.iter().map(|&x| x as f64).collect();
            chimera::analysis::pitch::yin_pitch(&frame, 48000.0, Default::default()).f0
        })
        .collect();
    // an unvoiced frame reads as 0 Hz, which would make the spread infinite
    let voiced: Vec<f64> = hz.iter().copied().filter(|&f| f > 0.0).collect();
    assert!(voiced.len() * 10 >= hz.len() * 9, "only {} of {} frames voiced", voiced.len(), hz.len());
    let (lo, hi) = voiced.iter().fold((f64::MAX, 0f64), |(l, h), &f| (l.min(f), h.max(f)));
    let cents = 1200.0 * (hi / lo).log2();
    assert!(cents.is_finite(), "spread {cents}");
    cents
}

#[test]
fn a_held_note_takes_a_new_vibrato_depth() {
    let mut e = Engine::new(48000.0);
    let mut singer = Singer::new();
    singer.vibrato = 0.0;
    singer.note_on(&mut e, 57, 96.0);
    pitch_spread(&mut e);
    let straight = pitch_spread(&mut e);
    e.set_sung_vibrato(100.0);
    pitch_spread(&mut e);
    let wavering = pitch_spread(&mut e);
    assert!(wavering > straight + 80.0, "spread {straight:.0} cents, then {wavering:.0}");
}
