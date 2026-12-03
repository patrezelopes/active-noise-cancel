use crate::config::NoiseColor;

/// xorshift32: barato, determinístico e seguro para o thread de áudio.
pub struct Rng(u32);

impl Rng {
    pub fn new(seed: u32) -> Self {
        Self(seed.max(1))
    }

    /// Uniforme em [-1, 1].
    #[inline]
    pub fn next_f32(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

pub fn power_db(p: f32) -> f32 {
    10.0 * p.max(1e-12).log10()
}

pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub fn db_to_pow(db: f32) -> f32 {
    10f32.powf(db / 10.0)
}

/// Gerador de ruído branco/rosa/marrom com RMS ≈ 1, de modo que o ganho em dB
/// corresponde ao nível de saída em dBFS. O ganho é suavizado por amostra.
pub struct NoiseGen {
    rng: Rng,
    pink: [f32; 7],
    brown: f32,
    gain: f32,
    smooth: f32,
}

// Normalizações medidas empiricamente (ver testes).
const WHITE_NORM: f32 = 1.732;
const PINK_NORM: f32 = 0.5694;
const BROWN_NORM: f32 = 17.46;

impl NoiseGen {
    pub fn new(seed: u32, rate: u32) -> Self {
        Self {
            rng: Rng::new(seed),
            pink: [0.0; 7],
            brown: 0.0,
            gain: 0.0,
            smooth: 1.0 - (-1.0 / (0.02 * rate as f32)).exp(),
        }
    }

    #[inline]
    pub fn raw(&mut self, color: NoiseColor) -> f32 {
        let w = self.rng.next_f32();
        match color {
            NoiseColor::Branco => w * WHITE_NORM,
            NoiseColor::Rosa => {
                // Filtro de Paul Kellet (refinado)
                let b = &mut self.pink;
                b[0] = 0.99886 * b[0] + w * 0.0555179;
                b[1] = 0.99332 * b[1] + w * 0.0750759;
                b[2] = 0.96900 * b[2] + w * 0.1538520;
                b[3] = 0.86650 * b[3] + w * 0.3104856;
                b[4] = 0.55000 * b[4] + w * 0.5329522;
                b[5] = -0.7616 * b[5] - w * 0.0168980;
                let p = b[0] + b[1] + b[2] + b[3] + b[4] + b[5] + b[6] + w * 0.5362;
                b[6] = w * 0.115926;
                p * PINK_NORM
            }
            NoiseColor::Marrom => {
                self.brown = (self.brown + 0.02 * w) / 1.02;
                self.brown * BROWN_NORM
            }
        }
    }

    #[inline]
    pub fn next(&mut self, color: NoiseColor, target_gain: f32) -> f32 {
        self.gain += (target_gain - self.gain) * self.smooth;
        (self.raw(color) * self.gain).clamp(-1.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_rms_is_about_one() {
        for c in NoiseColor::ALL {
            let mut g = NoiseGen::new(7, 48000);
            let n = 2_000_000;
            let mut acc = 0f64;
            for _ in 0..n {
                let v = g.raw(c) as f64;
                acc += v * v;
            }
            let rms = (acc / n as f64).sqrt();
            println!("{c:?}: rms = {rms:.4}");
            assert!((rms - 1.0).abs() < 0.1, "{c:?} rms {rms}");
        }
    }
}
