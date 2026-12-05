// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Chunk buffer for cross-thread audio transfer.
/// Used to transfer audio from callback thread to writer thread.
/// Size must accommodate native sample rates (48kHz typical) with headroom for I/O latency.
const CHUNK_BUFFER_SIZE: usize = 240000; // ~5 seconds at 48kHz for safe margin

// ============================================================================
// Lock-free split producer/consumer for StreamingAudioCapture
// ============================================================================

/// Producer side of the lock-free audio chunk channel.
/// Owned by the audio callback thread — NO Mutex required.
pub struct ChunkProducer {
    producer: HeapProd<f32>,
    overflow_count: Arc<AtomicUsize>,
}

/// Consumer side of the lock-free audio chunk channel.
/// Owned by the writer thread — NO Mutex required.
pub struct ChunkConsumer {
    consumer: HeapCons<f32>,
}

/// Create a lock-free audio chunk channel (producer + consumer).
///
/// The producer is moved into the cpal audio callback (real-time thread).
/// The consumer is moved into the writer thread (background thread).
/// No Mutex is needed — ringbuf handles thread safety internally.
pub fn create_chunk_channel() -> (ChunkProducer, ChunkConsumer) {
    create_chunk_channel_with_capacity(CHUNK_BUFFER_SIZE)
}

pub fn create_chunk_channel_with_capacity(capacity: usize) -> (ChunkProducer, ChunkConsumer) {
    let rb = HeapRb::<f32>::new(capacity);
    let (producer, consumer) = rb.split();
    (
        ChunkProducer {
            producer,
            overflow_count: Arc::new(AtomicUsize::new(0)),
        },
        ChunkConsumer { consumer },
    )
}

// SAFETY: ChunkProducer is moved into exactly one thread (audio callback).
// ringbuf::Producer is Send but not Sync, which is correct.
unsafe impl Send for ChunkProducer {}

// SAFETY: ChunkConsumer is moved into exactly one thread (writer thread).
// ringbuf::Consumer is Send but not Sync, which is correct.
unsafe impl Send for ChunkConsumer {}

impl ChunkProducer {
    /// Push samples into the buffer. Never blocks.
    /// If the buffer is full, discards oldest samples to make room (circular behavior).
    pub fn push(&mut self, data: &[f32]) {
        let available = self.producer.vacant_len();
        if data.len() > available {
            let count = self.overflow_count.fetch_add(1, Ordering::Relaxed);
            // Rate-limit overflow warnings to avoid log spam
            if count.is_multiple_of(500) {
                tracing::warn!(
                    "AudioChunkBuffer overflow #{}: tried to push {} samples, only {} available",
                    count + 1,
                    data.len(),
                    available
                );
            }
            // Push what we can (most recent data)
            if available > 0 {
                self.producer.push_slice(&data[data.len() - available..]);
            }
        } else {
            self.producer.push_slice(data);
        }
    }

    pub fn overflow_count(&self) -> usize {
        self.overflow_count.load(Ordering::Relaxed)
    }
}

impl ChunkConsumer {
    /// Drain all available samples from the buffer.
    pub fn drain(&mut self) -> Vec<f32> {
        let len = self.consumer.occupied_len();
        if len == 0 {
            return Vec::new();
        }
        let mut result = vec![0.0f32; len];
        self.consumer.pop_slice(&mut result);
        result
    }

    pub fn len(&self) -> usize {
        self.consumer.occupied_len()
    }

    pub fn is_empty(&self) -> bool {
        self.consumer.is_empty()
    }
}
