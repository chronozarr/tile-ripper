//! Cut-independent sample fingerprint. Every delivered sample contributes a hash
//! of its position and value; contributions add, so any split of a job into
//! chunks or units merges to the same result.
use crate::model::Window;
use crate::{fail, Pixels, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn splitmix64(z: u64) -> u64 {
    let z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn sample_hash(y: u64, x: u64, bits: u64) -> u64 {
    splitmix64(((y << 32) | x) ^ splitmix64(bits))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetSamples {
    pub count: u64,
    #[serde(with = "hex16")]
    pub checksum: u64,
}

mod hex16 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{v:016x}"))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        let text = String::deserialize(d)?;
        if text.len() != 16 {
            return Err(serde::de::Error::custom("checksum must be 16 hex digits"));
        }
        u64::from_str_radix(&text, 16).map_err(serde::de::Error::custom)
    }
}

/// Per-asset sample count and checksum, serialised as the plain map.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Samples(BTreeMap<String, AssetSamples>);

impl Samples {
    pub(crate) fn add(&mut self, asset_id: &str, window: &Window, pixels: &Pixels) -> Result<()> {
        if pixels.len() != window.width * window.height {
            return fail(&format!(
                "asset {asset_id}: {} samples delivered for a {}x{} window ({})",
                pixels.len(),
                window.width,
                window.height,
                window.width * window.height
            ));
        }
        let entry = self.0.entry(asset_id.to_owned()).or_default();
        let mut sum = 0u64;
        let mut put = |i: usize, bits: u64| {
            let y = (window.y + i / window.width) as u64;
            let x = (window.x + i % window.width) as u64;
            sum = sum.wrapping_add(sample_hash(y, x, bits));
        };
        match pixels {
            Pixels::UInt8(v) => v.iter().enumerate().for_each(|(i, &s)| put(i, s as u64)),
            Pixels::Int8(v) => v
                .iter()
                .enumerate()
                .for_each(|(i, &s)| put(i, s as u8 as u64)),
            Pixels::UInt16(v) => v.iter().enumerate().for_each(|(i, &s)| put(i, s as u64)),
            Pixels::Int16(v) => v
                .iter()
                .enumerate()
                .for_each(|(i, &s)| put(i, s as u16 as u64)),
            Pixels::UInt32(v) => v.iter().enumerate().for_each(|(i, &s)| put(i, s as u64)),
            Pixels::Float32(v) => v
                .iter()
                .enumerate()
                .for_each(|(i, s)| put(i, s.to_bits() as u64)),
            Pixels::Float64(v) => v.iter().enumerate().for_each(|(i, s)| put(i, s.to_bits())),
        }
        entry.count += pixels.len() as u64;
        entry.checksum = entry.checksum.wrapping_add(sum);
        Ok(())
    }

    pub fn merge(&mut self, other: Samples) {
        for (id, o) in other.0 {
            let e = self.0.entry(id).or_default();
            e.count += o.count;
            e.checksum = e.checksum.wrapping_add(o.checksum);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(x: usize, y: usize, width: usize, height: usize) -> Window {
        Window {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn hash_vectors() {
        assert_eq!(splitmix64(0), 0xe220a8397b1dcdaf);
        assert_eq!(sample_hash(0, 0, 0), 0xa706dd2f4d197e6f);
        assert_eq!(sample_hash(3, 7, 5), 0x431094bd35c2afef);
    }

    #[test]
    fn int16_and_float32_vectors() {
        let mut s = Samples::default();
        s.add("a", &win(10, 20, 2, 2), &Pixels::Int16(vec![1, -1, 0, 2]))
            .unwrap();
        assert_eq!(
            s.0["a"],
            AssetSamples {
                count: 4,
                checksum: 0x05e36e3ba07acede
            }
        );
        let mut f = Samples::default();
        f.add("a", &win(1, 0, 1, 1), &Pixels::Float32(vec![1.5]))
            .unwrap();
        assert_eq!(f.0["a"].checksum, 0x90381b814f8718ca);
    }

    #[test]
    fn split_chunks_merge_to_the_same_result() {
        let mut whole = Samples::default();
        whole
            .add("a", &win(10, 20, 2, 2), &Pixels::Int16(vec![1, -1, 0, 2]))
            .unwrap();
        let mut top = Samples::default();
        top.add("a", &win(10, 20, 2, 1), &Pixels::Int16(vec![1, -1]))
            .unwrap();
        let mut bottom = Samples::default();
        bottom
            .add("a", &win(10, 21, 2, 1), &Pixels::Int16(vec![0, 2]))
            .unwrap();
        top.merge(bottom);
        assert_eq!(top, whole);
    }

    #[test]
    fn length_mismatch_is_an_error() {
        let mut s = Samples::default();
        let e = s
            .add("a", &win(0, 0, 2, 2), &Pixels::UInt8(vec![1]))
            .unwrap_err();
        assert!(e.to_string().contains("asset a"));
    }

    #[test]
    fn serialised_form_is_the_plain_map() {
        let mut s = Samples::default();
        s.add("a", &win(10, 20, 2, 2), &Pixels::Int16(vec![1, -1, 0, 2]))
            .unwrap();
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(text, r#"{"a":{"count":4,"checksum":"05e36e3ba07acede"}}"#);
        assert_eq!(serde_json::from_str::<Samples>(&text).unwrap(), s);
    }
}
