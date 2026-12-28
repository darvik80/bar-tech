pub fn pcm16_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let channels = 1u16;
    let bits_per_sample = 16u16;
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let block_align = channels * bits_per_sample / 8;
    let data_len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Downsample / convert float WAV-ish PCM from Piper (often 22050) to 16k i16 LE.
pub fn resample_i16_to_16k(pcm: &[i16], src_rate: u32) -> Vec<u8> {
    if src_rate == 16000 {
        return pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    }
    sinc_resample(pcm, src_rate as f64 / 16000.0)
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .collect()
}

/// Taps on each side of the interpolation point. 16 gives a Hann-windowed sinc
/// with roughly -30 dB stopband, enough to keep 22.05 kHz content out of the
/// 8 kHz Nyquist of the 16 kHz target.
const RESAMPLE_TAPS: i64 = 16;

/// Band-limited resampling by factor `ratio` (input samples per output sample).
///
/// Taking `pcm[(i * ratio) as usize]` — the previous behaviour — lands 0 or 1
/// samples away from the ideal position in an irregular pattern. On 22050 →
/// 16000 that is a whole-sample time jitter repeated every few samples, which
/// is what made Piper's voice sound rough and slightly stuttering, and it also
/// folds 8-11 kHz content down into the audible band.
fn sinc_resample(pcm: &[i16], ratio: f64) -> Vec<i16> {
    let out_len = ((pcm.len() as f64) / ratio) as usize;
    // Keep the passband below both source and target Nyquist.
    let cutoff = 0.9f64 * 1.0f64.min(1.0 / ratio);
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let centre = i as f64 * ratio;
        let base = centre.floor() as i64;
        let mut acc = 0.0f64;
        let mut norm = 0.0f64;
        for j in -RESAMPLE_TAPS..=RESAMPLE_TAPS {
            let k = base + j;
            let Some(&x) = pcm.get(usize::try_from(k).unwrap_or(usize::MAX)) else {
                continue;
            };
            let d = k as f64 - centre;
            let h = sinc(cutoff * d) * hann(d);
            acc += f64::from(x) * h;
            norm += h;
        }
        let v = if norm > 0.0 { acc / norm } else { 0.0 };
        out.push(v.round().clamp(-32768.0, 32767.0) as i16);
    }
    out
}

/// Normalized sinc: sin(pi x) / (pi x), with the limit 1 at zero. The cutoff is
/// folded into the argument, so the kernel is a lowpass with that bandwidth.
fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        return 1.0;
    }
    let px = std::f64::consts::PI * x;
    px.sin() / px
}

/// Hann window over the kernel support, tapering the outer taps to zero.
fn hann(d: f64) -> f64 {
    let t = d / RESAMPLE_TAPS as f64;
    if t.abs() >= 1.0 {
        return 0.0;
    }
    0.5 + 0.5 * (std::f64::consts::PI * t).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f64, rate: u32, secs: f64, amp: f64) -> Vec<i16> {
        let n = (rate as f64 * secs) as usize;
        (0..n)
            .map(|i| {
                let s = amp * (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin();
                s.round().clamp(-32767.0, 32767.0) as i16
            })
            .collect()
    }

    fn le_bytes_to_i16(v: &[u8]) -> Vec<i16> {
        v.chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    /// Skip the kernel's edge ramp so only steady-state behaviour is measured.
    fn middle(pcm: &[i16]) -> Vec<i16> {
        let skip = pcm.len() / 4;
        pcm[skip..pcm.len() - skip].to_vec()
    }

    fn rms(pcm: &[i16]) -> f64 {
        (pcm.iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / pcm.len() as f64)
            .sqrt()
    }

    /// Falling zero crossings = completed cycles. Counting sign *changes* would
    /// double-count whenever a sample lands exactly on zero, which happens for a
    /// 1 kHz tone at 16 kHz (every 8th sample).
    fn cycles(pcm: &[i16]) -> usize {
        pcm.windows(2).filter(|w| w[0] >= 0 && w[1] < 0).count()
    }

    fn resampled(pcm: &[i16], rate: u32) -> Vec<i16> {
        le_bytes_to_i16(&resample_i16_to_16k(pcm, rate))
    }

    #[test]
    fn one_khz_tone_keeps_its_amplitude_and_pitch() {
        let src = tone(1_000.0, 22_050, 1.0, 12_000.0);
        let out = middle(&resampled(&src, 22_050));
        let ratio = rms(&out) / rms(&middle(&src));
        assert!((0.9..=1.1).contains(&ratio), "amplitude ratio {ratio}");
        // middle() keeps 0.5 s of the 1 kHz tone = 500 cycles.
        let cycles = cycles(&out) as f64;
        assert!((cycles - 500.0).abs() / 500.0 < 0.03, "cycles {cycles}");
    }

    #[test]
    fn content_above_sixteen_khz_nyquist_is_not_folded_into_the_band() {
        // 10 kHz at 22.05 kHz would alias to 6 kHz at 16 kHz — the old
        // sample-truncating resampler passed it through almost untouched.
        let src = tone(10_000.0, 22_050, 1.0, 12_000.0);
        let out = resampled(&src, 22_050);
        let ratio = rms(&middle(&out)) / rms(&middle(&src));
        assert!(
            ratio < 0.15,
            "10 kHz leaked through at {ratio} of its level"
        );
    }

    #[test]
    fn output_length_matches_the_target_rate() {
        let src = tone(440.0, 22_050, 2.0, 8_000.0);
        let out = resampled(&src, 22_050);
        assert!(
            (out.len() as f64 - 32_000.0).abs() < 4.0,
            "len {}",
            out.len()
        );
        // An already-16k stream must pass through bit-exact.
        let at16 = tone(440.0, 16_000, 0.5, 8_000.0);
        assert_eq!(le_bytes_to_i16(&resample_i16_to_16k(&at16, 16_000)), at16);
    }
}
