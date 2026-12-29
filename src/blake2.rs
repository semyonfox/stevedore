//! BLAKE2b (RFC 7693) with 9 bytes of output, because names in the shared folder have to stay the same between versions
const IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];
/// which word each step mixes in, one hex digit each
const ORDER: [u64; 10] = [
    0x0123456789abcdef,
    0xea489fd61c02b753,
    0xb8c052fdae367194,
    0x7931dcbe265a40f8,
    0x905724afe1bc683d,
    0x2c6a0b834d75fe19,
    0xc51fed4a0763928b,
    0xdb7ec13950f4862a,
    0x6fe9b308c2d714a5,
    0xa2847615fb9e3cd0,
];
const MIX: [[usize; 4]; 8] =
    [[0, 4, 8, 12], [1, 5, 9, 13], [2, 6, 10, 14], [3, 7, 11, 15], [0, 5, 10, 15], [1, 6, 11, 12], [2, 7, 8, 13], [3, 4, 9, 14]];

fn compress(h: &mut [u64; 8], block: &[u8], seen: u64, last: bool) {
    let word = |i: usize| u64::from_le_bytes(std::array::from_fn(|b| block.get(i * 8 + b).copied().unwrap_or(0)));
    let mut v: [u64; 16] = std::array::from_fn(|i| if i < 8 { h[i] } else { IV[i - 8] });
    v[12] ^= seen;
    if last {
        v[14] = !v[14];
    }
    for round in 0..12 {
        let order = ORDER[round % 10];
        for (i, [a, b, c, d]) in MIX.into_iter().enumerate() {
            let pick = |n: usize| word((order >> (60 - 4 * n) & 15) as usize);
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(pick(2 * i));
            v[d] = (v[d] ^ v[a]).rotate_right(32);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(24);
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(pick(2 * i + 1));
            v[d] = (v[d] ^ v[a]).rotate_right(16);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(63);
        }
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

pub fn hex9(key: &[u8], data: &[u8]) -> String {
    let mut h = IV;
    h[0] ^= 0x0101_0000 ^ (key.len() as u64) << 8 ^ 9;
    let mut all = key.to_vec();
    if !key.is_empty() {
        all.resize(128, 0);
    }
    all.extend_from_slice(data);
    let count = all.len().div_ceil(128).max(1);
    for i in 0..count {
        let end = all.len().min((i + 1) * 128);
        compress(&mut h, &all[i * 128..end], end as u64, i + 1 == count);
    }
    h.iter().flat_map(|x| x.to_le_bytes()).take(9).map(|b| format!("{b:02x}")).collect()
}
