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
    fn dot_com_resto() {
        let a: Vec<f32> = (0..11).map(|i| i as f32).collect();
        assert_eq!(dot(&a, &a), (0..11).map(|i| (i * i) as f32).sum::<f32>());
    }
}
