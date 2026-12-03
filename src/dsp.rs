//! Primitivas de DSP: linha de atraso, produto escalar, ruído branco e conversões de dB.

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

/// Linha de atraso com buffer duplicado: `window()` devolve sempre uma fatia
/// contígua com a amostra mais recente em `[0]` e a mais antiga em `[n-1]`.
pub struct Delay {
    buf: Vec<f32>,
    n: usize,
    pos: usize,
}

impl Delay {
    pub fn new(n: usize) -> Self {
        let n = n.max(1);
        Self { buf: vec![0.0; 2 * n], n, pos: 0 }
    }

    #[inline]
    pub fn push(&mut self, x: f32) {
        self.pos = if self.pos == 0 { self.n - 1 } else { self.pos - 1 };
        self.buf[self.pos] = x;
        self.buf[self.pos + self.n] = x;
    }

    #[inline]
    pub fn window(&self) -> &[f32] {
        &self.buf[self.pos..self.pos + self.n]
    }

    pub fn clear(&mut self) {
        self.buf.fill(0.0);
    }
}

/// Produto escalar sobre o menor comprimento, em blocos de 8 para vetorizar.
#[inline]
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let ca = a.chunks_exact(8);
    let cb = b.chunks_exact(8);
    let (ra, rb) = (ca.remainder(), cb.remainder());
    let mut acc = [0f32; 8];
    for (x, y) in ca.zip(cb) {
        for i in 0..8 {
            acc[i] += x[i] * y[i];
        }
    }
    let mut s: f32 = acc.iter().sum();
    for (x, y) in ra.iter().zip(rb) {
        s += x * y;
    }
    s
}

/// y += a · x
#[inline]
pub fn axpy(y: &mut [f32], a: f32, x: &[f32]) {
    for (yi, xi) in y.iter_mut().zip(x) {
        *yi += a * xi;
    }
}

/// Biquad (RBJ), forma direta II transposta.
#[derive(Clone, Copy, Default)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    pub fn lowpass(rate: f32, f: f32, q: f32) -> Self {
        let w = std::f32::consts::TAU * f / rate;
        let (sn, cs) = w.sin_cos();
        let alpha = sn / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - cs) / 2.0 / a0,
            b1: (1.0 - cs) / a0,
            b2: (1.0 - cs) / 2.0 / a0,
            a1: -2.0 * cs / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Passa-baixa Butterworth de 4ª ordem (dois biquads).
#[derive(Clone, Copy, Default)]
pub struct Lowpass4(Biquad, Biquad);

impl Lowpass4 {
    pub fn new(rate: f32, f: f32) -> Self {
        Self(Biquad::lowpass(rate, f, 0.5412), Biquad::lowpass(rate, f, 1.3066))
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        self.1.process(self.0.process(x))
    }
}

pub fn power_db(p: f32) -> f32 {
    10.0 * p.max(1e-12).log10()
}

pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_janela_mais_nova_primeiro() {
        let mut d = Delay::new(3);
        for x in [1.0, 2.0, 3.0, 4.0] {
            d.push(x);
        }
        assert_eq!(d.window(), &[4.0, 3.0, 2.0]);
    }

    #[test]
    fn passa_baixa_corta_agudos() {
        let rate = 16_000.0;
        let rms = |f: f32| {
            let mut lp = Lowpass4::new(rate, 1000.0);
            let mut acc = 0.0;
            for n in 0..16_000 {
                let y = lp.process((std::f32::consts::TAU * f * n as f32 / rate).sin());
                if n > 4000 {
                    acc += y * y;
                }
            }
            (acc / 12_000.0).sqrt()
        };
        assert!(rms(200.0) > 0.65, "200 Hz passa");
        assert!(rms(5000.0) < 0.01, "5 kHz corta");
    }

    #[test]
    fn dot_com_resto() {
        let a: Vec<f32> = (0..11).map(|i| i as f32).collect();
        assert_eq!(dot(&a, &a), (0..11).map(|i| (i * i) as f32).sum::<f32>());
    }
}
