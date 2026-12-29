//! AAC stream configuration (ISO/IEC 14496-3): the AudioSpecificConfig, ADTS frame headers, and
//! the codec data Media Foundation types carry (`MF_MT_USER_DATA`: HEAACWAVEINFO's 12 bytes after
//! WAVEFORMATEX, then the AudioSpecificConfig, for MFAudioFormat_AAC; the AudioSpecificConfig
//! alone for MFAudioFormat_RAW_AAC1). Written from the standard and Microsoft's documentation.

use crate::bits::BitReader;

/// Table 1.18: samplingFrequencyIndex -> Hz.
const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// What an AudioSpecificConfig says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig {
    pub object_type: u32,
    pub sample_rate: u32,
    /// channelConfiguration (0 = defined in the stream's program config element).
    pub channel_config: u32,
    /// The raw AudioSpecificConfig bytes (the decoder's configuration).
    pub raw: Vec<u8>,
}

impl AudioConfig {
    /// Parses an AudioSpecificConfig (§1.6.2.1) as far as object type, rate and channels.
    pub fn parse(asc: &[u8]) -> Option<AudioConfig> {
        let mut r = BitReader::new(asc);
        let object_type = match r.u(5).ok()? {
            31 => 32 + r.u(6).ok()?,
            t => t,
        };
        let sample_rate = match r.u(4).ok()? {
            15 => r.u(24).ok()?,
            i => *RATES.get(i as usize)?,
        };
        let channel_config = r.u(4).ok()?;
        if object_type == 0 || sample_rate == 0 || channel_config > 7 {
            return None;
        }
        Some(AudioConfig {
            object_type,
            sample_rate,
            channel_config,
            raw: asc.to_vec(),
        })
    }

    /// Channels for channelConfiguration 1..=7 (Table 1.19); None for 0 (PCE).
    pub fn channels(&self) -> Option<u32> {
        match self.channel_config {
            0 => None,
            7 => Some(8),
            c => Some(c),
        }
    }

    /// A two-byte AudioSpecificConfig for an object type, rate and channel configuration.
    pub fn make(object_type: u32, sample_rate: u32, channel_config: u32) -> Option<AudioConfig> {
        let idx = RATES.iter().position(|&r| r == sample_rate)? as u32;
        let v = (object_type << 11) | (idx << 7) | (channel_config << 3);
        AudioConfig::parse(&[(v >> 8) as u8, v as u8])
    }
}

/// HEAACWAVEINFO's fields after WAVEFORMATEX (the start of MF_MT_USER_DATA for MFAudioFormat_AAC).
pub const HEAAC_INFO_LEN: usize = 12;

/// The AudioSpecificConfig in a type's MF_MT_USER_DATA: after the 12-byte HEAACWAVEINFO part for
/// MFAudioFormat_AAC (`with_info`), alone for MFAudioFormat_RAW_AAC1. Extra trailing bytes are
/// allowed; a config cut short is not.
pub fn user_data_config(user_data: &[u8], with_info: bool) -> Option<AudioConfig> {
    let asc = if with_info {
        user_data.get(HEAAC_INFO_LEN..)?
    } else {
        user_data
    };
    AudioConfig::parse(asc)
}

/// An ADTS frame header (§1.A.2.2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adts {
    pub header_len: usize,
    pub frame_len: usize,
    pub config: AudioConfig,
}

/// Parses the ADTS header at the start of `data`.
pub fn adts_header(data: &[u8]) -> Option<Adts> {
    if data.len() < 7 || data[0] != 0xff || data[1] & 0xf6 != 0xf0 {
        return None;
    }
    let protection_absent = data[1] & 1 != 0;
    let profile = (data[2] >> 6) as u32; // object type - 1
    let rate_idx = ((data[2] >> 2) & 0xf) as usize;
    let channel_config = (((data[2] & 1) << 2) | (data[3] >> 6)) as u32;
    let frame_len =
        (((data[3] & 3) as usize) << 11) | ((data[4] as usize) << 3) | (data[5] >> 5) as usize;
    let header_len = if protection_absent { 7 } else { 9 };
    if frame_len < header_len {
        return None;
    }
    let config = AudioConfig::make(profile + 1, *RATES.get(rate_idx)?, channel_config)?;
    Some(Adts {
        header_len,
        frame_len,
        config,
    })
}

/// The channel mask Windows' AAC decoder gives 3..=6 channels (KSAUDIO_SPEAKER_* layouts).
pub fn channel_mask(channels: u32) -> Option<u32> {
    const FL: u32 = 0x1;
    const FR: u32 = 0x2;
    const FC: u32 = 0x4;
    const LFE: u32 = 0x8;
    const BL: u32 = 0x10;
    const BR: u32 = 0x20;
    const BC: u32 = 0x100;
    Some(match channels {
        3 => FL | FR | BC,
        4 => FL | FR | BL | BR,
        5 => FL | FR | BL | BR | FC,
        6 => FL | FR | FC | LFE | BL | BR,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_specific_configs() {
        let c = AudioConfig::parse(&[0x12, 0x08]).unwrap();
        assert_eq!(
            (c.object_type, c.sample_rate, c.channel_config),
            (2, 44100, 1)
        );
        // explicit 24-bit frequency
        let c = AudioConfig::parse(&[0x17, 0x80, 0x56, 0x22, 0x08]).unwrap();
        assert_eq!(
            (c.object_type, c.sample_rate, c.channel_config),
            (2, 44100, 1)
        );
        assert_eq!(
            AudioConfig::parse(&[0x11, 0x90]).unwrap().sample_rate,
            48000
        );
        assert!(AudioConfig::parse(&[0x12]).is_none());
        assert!(AudioConfig::parse(&[0x17, 0x80, 0x56, 0x22]).is_none());
        assert_eq!(
            AudioConfig::make(2, 44100, 1).unwrap().raw,
            vec![0x12, 0x08]
        );
    }

    #[test]
    fn user_data_forms() {
        let ud = [0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x12, 0x08];
        assert_eq!(user_data_config(&ud, true).unwrap().sample_rate, 44100);
        assert!(user_data_config(&ud[..13], true).is_none());
        assert!(user_data_config(&[0x12, 0x08, 0x00], false).is_some());
    }

    #[test]
    fn adts() {
        // AAC-LC 44.1 kHz stereo, 371-byte frame, no CRC
        let h = [0xff, 0xf1, 0x50, 0x80, 0x2e, 0x7f, 0xfc];
        let a = adts_header(&h).unwrap();
        assert_eq!((a.header_len, a.frame_len), (7, 371));
        assert_eq!(
            (
                a.config.object_type,
                a.config.sample_rate,
                a.config.channel_config
            ),
            (2, 44100, 2)
        );
        assert!(adts_header(&h[..6]).is_none());
        assert!(adts_header(&[0xff, 0xe1, 0x50, 0x80, 0x2e, 0x7f, 0xfc]).is_none());
    }
}
