use crate::{
    config::{Config, OutputConfig},
    measurement_log::MeasurementLog,
    tracker::Measurement,
    zmq_output::ZmqPublisher,
};
use anyhow::{Context, Result};
use std::{
    net::{SocketAddr, UdpSocket},
    path::{Path, PathBuf},
};

pub struct Publisher {
    socket: Option<UdpSocket>,
    target: Option<SocketAddr>,
    recording: Option<MeasurementLog>,
    recording_path: Option<PathBuf>,
    zmq: Option<ZmqPublisher>,
    disabled: bool,
}
impl Publisher {
    pub fn new(config: &Config, path: &Path) -> Result<Self> {
        let mut resolved = config.output.clone();
        if !resolved.jsonl_path.is_empty() {
            resolved.jsonl_path = config
                .resolve(path, &resolved.jsonl_path)
                .to_string_lossy()
                .into_owned();
        }
        Self::open(&resolved)
    }

    pub fn open(output: &OutputConfig) -> Result<Self> {
        let OutputConfig {
            enabled,
            bind,
            target,
            jsonl_path,
            zmq_enabled,
            zmq_bind,
        } = output;
        let socket = if *enabled {
            let socket = UdpSocket::bind(bind).with_context(|| {
                format!("Bind output port {bind}; choose a unique sender port for each instance")
            })?;
            socket.set_nonblocking(true)?;
            Some(socket)
        } else {
            None
        };
        let target = if *enabled {
            Some(target.parse()?)
        } else {
            None
        };
        let (recording, recording_path) = if jsonl_path.is_empty() {
            (None, None)
        } else {
            let p = PathBuf::from(jsonl_path);
            if let Some(parent) = p.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            (Some(MeasurementLog::new(&p)?), Some(p))
        };
        Ok(Self {
            socket,
            target,
            recording,
            recording_path,
            zmq: if *zmq_enabled {
                Some(ZmqPublisher::new(zmq_bind.clone())?)
            } else {
                None
            },
            disabled: false,
        })
    }

    /// Closes ZMQ PUB, UDP socket, and JSONL measurement log cleanly so no
    /// telemetry is published while disabled (e.g. during GUI sample fallback).
    pub fn disable(&mut self) {
        if let Some(mut w) = self.recording.take() {
            let _ = w.finish();
        }
        if let Some(path) = self.recording_path.take()
            && std::fs::metadata(&path).is_ok_and(|m| m.len() == 0)
        {
            let _ = std::fs::remove_file(&path);
        }
        if let Some(mut zmq) = self.zmq.take() {
            let _ = zmq.finish();
        }
        self.socket = None;
        self.target = None;
        self.disabled = true;
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    pub fn set_provenance(
        &mut self,
        source_kind: &str,
        source_fallback: bool,
        session_id: Option<&str>,
    ) {
        if let Some(zmq) = &mut self.zmq {
            zmq.set_provenance(source_kind, source_fallback, session_id);
        }
    }

    pub fn send(&mut self, measurement: &Measurement) -> Result<bool> {
        if self.disabled {
            return Ok(true);
        }
        if let Some(zmq) = &mut self.zmq {
            zmq.send(measurement)?;
        }
        let json = if self.socket.is_some() || self.recording.is_some() {
            serde_json::to_vec(measurement)?
        } else {
            Vec::new()
        };
        let mut sent = true;
        if let (Some(socket), Some(target)) = (&self.socket, self.target) {
            match socket.send_to(&json, target) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => sent = false,
                Err(e) => return Err(e).context("Send measurement over UDP"),
            }
        }
        if let Some(recording) = &self.recording {
            recording.send(json)?;
        }

        Ok(sent)
    }

    pub fn flush(&mut self) -> Result<()> {
        if let Some(w) = &mut self.recording {
            w.finish()?;
        }
        if let Some(zmq) = &mut self.zmq {
            zmq.finish()?;
        }
        Ok(())
    }

    pub fn zmq_dropped(&self) -> u64 {
        self.zmq.as_ref().map_or(0, |z| z.dropped)
    }

    pub fn zmq_subscribers(&self) -> usize {
        self.zmq.as_ref().map_or(0, ZmqPublisher::subscribers)
    }
}
