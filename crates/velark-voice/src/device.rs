//! The microphone and the speakers of this computer.
use crate::{
    chat::{News, Tell},
    keep::Open,
    sound::{Cutter, FRAME, Mixer, RATE, Resampler},
};
use cpal::{
    Device, Error, ErrorKind, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    SupportedStreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use std::{
    collections::VecDeque,
    hash::Hash,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::mpsc;

/// A frame and when it was complete.
pub type Captured = (Instant, [i16; FRAME]);

/// Whether the sound goes on after this.
fn is_harmless(e: &Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied | ErrorKind::Xrun
    )
}

/// Told once for each device: some systems repeat an error with every buffer.
pub fn complain(tell: &Tell) -> impl FnMut(Error) + Send + 'static {
    let mut tell = Some(tell.clone());
    move |e| {
        if !is_harmless(&e)
            && let Some(tell) = tell.take()
        {
            tell(News::Note(format!("* sound: {e}")));
        }
    }
}

/// Hears of the end of a stream, for `keep`.
fn ending() -> (impl FnMut(Error) + Send + 'static, mpsc::Receiver<()>) {
    let (end, ended) = mpsc::channel(1);
    let failed = move |e| {
        if !is_harmless(&e) {
            let _ = end.try_send(());
        }
    };
    (failed, ended)
}

/// Like `play`, for `keep`.
pub fn play_on<S: Source>(
    mixer: Arc<Mutex<S>>,
    part: Option<&str>,
) -> Result<Open<Stream>, String> {
    let (failed, ended) = ending();
    let _stream = play(mixer, part, failed).map_err(|e| e.to_string())?;
    Ok(Open { _stream, ended })
}

/// Like `record`, for `keep`.
pub fn record_on(
    frames: mpsc::Sender<Captured>,
    part: Option<&str>,
) -> Result<Open<Stream>, String> {
    let (failed, ended) = ending();
    let _stream = record(frames, part, failed).map_err(|e| e.to_string())?;
    Ok(Open { _stream, ended })
}

/// Call `$run` with the type of the samples.
macro_rules! typed {
    ($format:expr, $run:ident($($arg:expr),*)) => {
        match $format {
            SampleFormat::I8 => $run::<i8>($($arg),*),
            SampleFormat::I16 => $run::<i16>($($arg),*),
            SampleFormat::I32 => $run::<i32>($($arg),*),
            SampleFormat::U8 => $run::<u8>($($arg),*),
            SampleFormat::U16 => $run::<u16>($($arg),*),
            SampleFormat::F32 => $run::<f32>($($arg),*),
            SampleFormat::F64 => $run::<f64>($($arg),*),
            _ => Err(ErrorKind::UnsupportedConfig.into()),
        }
    };
}

/// Record until the stream is dropped or has `failed`. Frames that nobody takes in time are dropped.
/// `part` is a part of the name of a device, or `None` for the usual one.
pub fn record(
    frames: mpsc::Sender<Captured>,
    part: Option<&str>,
    failed: impl FnMut(Error) + Send + 'static,
) -> Result<Stream, Error> {
    let host = cpal::default_host();
    let all = || Ok(host.input_devices()?.collect());
    let device = choose(part, host.default_input_device(), all)?;
    let config = device.default_input_config()?;
    let stream = typed!(
        config.sample_format(),
        record_as(&device, config.into(), frames, failed)
    )?;
    stream.play()?;
    Ok(stream)
}

fn record_as<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    frames: mpsc::Sender<Captured>,
    failed: impl FnMut(Error) + Send + 'static,
) -> Result<Stream, Error>
where
    f32: FromSample<T>,
{
    let mut cutter = Cutter::new(config.sample_rate);
    let channels = usize::from(config.channels.max(1));
    let heard = move |data: &[T], _: &_| {
        let now = Instant::now();
        for all in data.chunks_exact(channels) {
            let sum: f32 = all.iter().map(|s| f32::from_sample_(*s)).sum();
            cutter.push(sum / channels as f32, |frame| {
                let _ = frames.try_send((now, frame));
            });
        }
    };
    device.build_input_stream(config, heard, failed, None)
}

/// What the speakers can play: samples at `RATE`, one at a time.
pub trait Source: Send + 'static {
    fn next_sample(&mut self) -> f32;
}
impl<K: Hash + Eq + Send + 'static> Source for Mixer<K> {
    fn next_sample(&mut self) -> f32 {
        self.next_sample()
    }
}

/// Play what is in the mixer, or another source, until the stream is dropped or has
/// `failed`.
pub fn play<S: Source>(
    mixer: Arc<Mutex<S>>,
    part: Option<&str>,
    failed: impl FnMut(Error) + Send + 'static,
) -> Result<Stream, Error> {
    let host = cpal::default_host();
    let all = || Ok(host.output_devices()?.collect());
    let device = choose(part, host.default_output_device(), all)?;
    let config = device.default_output_config()?;
    let stream = typed!(
        config.sample_format(),
        play_as(&device, config.into(), mixer, failed)
    )?;
    stream.play()?;
    Ok(stream)
}

fn play_as<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    mixer: Arc<Mutex<impl Source>>,
    failed: impl FnMut(Error) + Send + 'static,
) -> Result<Stream, Error> {
    let mut resampler = Resampler::new(RATE, config.sample_rate);
    let channels = usize::from(config.channels.max(1));
    let mut ready = VecDeque::new();
    let wanted = move |data: &mut [T], _: &_| {
        let mut mixer = mixer.lock().unwrap_or_else(|e| e.into_inner());
        for all in data.chunks_mut(channels) {
            let sample = loop {
                match ready.pop_front() {
                    Some(sample) => break sample,
                    None => resampler.push(mixer.next_sample(), |s| ready.push_back(s)),
                }
            };
            all.fill(T::from_sample_(sample));
        }
    };
    device.build_output_stream(config, wanted, failed, None)
}

/// What the devices that `record` and `play` would open work with, without their names.
/// Opens none.
pub fn formats(mic: Option<&str>, speakers: Option<&str>) -> String {
    let host = cpal::default_host();
    let microphones = || Ok(host.input_devices()?.collect());
    let mic = choose(mic, host.default_input_device(), microphones)
        .and_then(|device| device.default_input_config());
    let all = || Ok(host.output_devices()?.collect());
    let speakers = choose(speakers, host.default_output_device(), all)
        .and_then(|device| device.default_output_config());
    let say = |config: Result<SupportedStreamConfig, Error>| match config {
        Ok(c) => format!(
            "{} Hz, {} channels, {}",
            c.sample_rate(),
            c.channels(),
            c.sample_format()
        ),
        Err(_) => "none".into(),
    };
    format!("microphone: {}; speakers: {}", say(mic), say(speakers))
}

/// The names of all microphones and all speakers, the usual one first. Opens none.
pub fn names() -> [Vec<String>; 2] {
    let host = cpal::default_host();
    // If the system will not list them, the usual one is still worth showing.
    let list = |usual: Option<Device>, all: Vec<Device>| {
        let mut names: Vec<_> = usual.iter().map(Device::to_string).collect();
        for device in all {
            let name = device.to_string();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    };
    let microphones = host.input_devices().map_or(vec![], Iterator::collect);
    let speakers = host.output_devices().map_or(vec![], Iterator::collect);
    [
        list(host.default_input_device(), microphones),
        list(host.default_output_device(), speakers),
    ]
}

/// Whether a device is meant by what the user typed: a part of its name, in any case.
fn is_meant(name: &str, part: &str) -> bool {
    name.to_lowercase().contains(&part.to_lowercase())
}

/// The usual device, or the first whose name has `part` in it.
fn choose(
    part: Option<&str>,
    usual: Option<Device>,
    all: impl FnOnce() -> Result<Vec<Device>, Error>,
) -> Result<Device, Error> {
    let found = match part {
        None => usual,
        Some(part) => {
            let mut all = all()?;
            let names: Vec<_> = all.iter().map(Device::to_string).collect();
            best(&names, part).map(|at| all.swap_remove(at))
        }
    };
    found.ok_or_else(|| ErrorKind::DeviceNotAvailable.into())
}

/// The device of exactly this name if there is one, as chosen in a list. Otherwise the first
/// that has `part` in it.
fn best(names: &[String], part: &str) -> Option<usize> {
    let exact = |name: &String| name.to_lowercase() == part.to_lowercase();
    let found = names.iter().position(exact);
    found.or_else(|| names.iter().position(|name| is_meant(name, part)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_part_of_the_name_is_enough() {
        assert!(is_meant("Headset (Astro A10)", "astro"));
        assert!(!is_meant("Headset (Astro A10)", "a20"));
    }

    #[test]
    fn a_whole_name_is_not_taken_for_a_longer_one() {
        let names = ["AirPods Max".to_owned(), "AirPods".to_owned()];
        assert_eq!(best(&names, "airpods"), Some(1));
        assert_eq!(best(&names, "max"), Some(0));
        assert_eq!(best(&names, "pods"), Some(0));
        assert_eq!(best(&names, "usb"), None);
    }

    /// Plays silence.
    #[test]
    #[ignore = "needs speakers"]
    fn the_speakers_take_what_is_in_the_mixer() {
        let mixer = Arc::new(Mutex::new(Mixer::default()));
        for number in 0..5 {
            mixer.lock().unwrap().add((), number, [0; FRAME]);
        }
        assert!(!mixer.lock().unwrap().is_dry());
        let stream = play(mixer.clone(), None, |_| {}).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        drop(stream);
        assert!(mixer.lock().unwrap().is_dry());
    }
}
