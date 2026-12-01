//! 共有メモリのリングバッファ上の 1 対 1（SPSC）チャネル（ADR-0054）。
//!
//! 領域（`SharedRegion`）は固定長・8 バイト境界のスロットの並びと、送り手と受け手が共有する
//! 制御ブロック（`RingControl`：書き込み位置・読み出し位置・切断フラグ）からなる。
//!
//! - 送信: 送り手が持つ 8 バイト境界の作業領域で Cap'n Proto のメッセージを組み立て、その
//!   1 セグメントをスロットへ 1 回コピーし、先頭 8 バイトにセグメント表を書く。Cap'n Proto は
//!   メモリ上の表現がそのまま転送形式なので、直列化の処理はない。作業領域からヒープへあふれた
//!   メッセージは、直列化すると必ずスロットより大きくなる（2 セグメント分の表 16 バイト＋使った分＋
//!   入らなかった割り当て > スロット）ため `TooLarge` とし、何も公開しない。
//!   スロットの中で直接組み立てられないのは、capnp の `Builder` が破棄時に使った領域を 0 で
//!   消すため。消さない `Allocator` を作るには `unsafe impl` が要り、ADR-0013 で禁止している（ADR-0054）。
//! - 受信: スロットのバイト列から `read_message_from_flat_slice_no_alloc` で読み、
//!   デシリアライズもコピーもせずにフィールドを参照する。`Received` を手放すとスロットを返す。
//!
//! 位置は単調増加の `u64` で、`head - tail` が使用中のスロット数。送り手だけが `head` を、
//! 受け手だけが `tail` を進め、それぞれ Release で公開して相手は Acquire で読む（Lamport の SPSC キュー）。
//! スロットの中身は各領域の実装が守る（`HeapRegion` はスロットごとの `Mutex`。正しく使えば競合しない）。

use capnp::Word;
use capnp::message::{Builder, ReaderOptions, ScratchSpaceHeapAllocator};
use capnp::serialize::{self, NoAllocSliceSegments};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use thiserror::Error;

/// スロットの先頭に置く、1 セグメント分の Cap'n Proto セグメント表（8 バイト）。
const SEGMENT_TABLE_BYTES: usize = 8;

/// 送り手と受け手が共有する制御ブロック。
#[derive(Debug, Default)]
pub struct RingControl {
    /// 次に書くメッセージの通し番号（送り手だけが進める）。
    head: AtomicU64,
    /// 次に読むメッセージの通し番号（受け手だけが進める）。
    tail: AtomicU64,
    /// どちらかの端が閉じた。
    closed: AtomicBool,
    /// チャネルを作った（1 つの領域に 1 組だけ）。
    attached: AtomicBool,
}

/// リングの領域。プロセス内なら `HeapRegion`、マイクロカーネルではページを共有する実装が入る（ADR-0047）。
///
/// 実装の約束:
/// - `slot` が返すスロットは `slot_words()` 語の長さで、8 バイト境界に置かれる（`Word` の並び）。
/// - 同じスロットを同時に 2 か所から書き換えさせない（チャネルは使用中のスロットを重ねて取らない）。
pub trait SharedRegion: Send + Sync + fmt::Debug {
    /// スロットへの排他的な参照。
    type Slot<'a>: DerefMut<Target = [Word]>
    where
        Self: 'a;

    fn control(&self) -> &RingControl;
    fn slot_count(&self) -> usize;
    fn slot_words(&self) -> usize;
    fn slot(&self, index: usize) -> Self::Slot<'_>;
}

/// プロセス内のヒープに確保した領域。
pub struct HeapRegion {
    control: RingControl,
    slots: Box<[Mutex<Box<[Word]>>]>,
    slot_words: usize,
}

impl fmt::Debug for HeapRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeapRegion")
            .field("slots", &self.slots.len())
            .field("slot_bytes", &(self.slot_words * 8))
            .field("control", &self.control)
            .finish()
    }
}

impl HeapRegion {
    /// `slot_count` 個の `slot_bytes` バイトのスロットを確保する。
    ///
    /// # Errors
    /// スロットがない、またはスロットが 8 の倍数でないか小さすぎる（16 バイト未満）場合。
    pub fn new(slot_count: usize, slot_bytes: usize) -> Result<Self, RingError> {
        if slot_count == 0 {
            return Err(RingError::InvalidLayout(
                "at least one slot is required".into(),
            ));
        }
        if slot_bytes % 8 != 0 || slot_bytes < 2 * SEGMENT_TABLE_BYTES {
            return Err(RingError::InvalidLayout(format!(
                "slot size must be a multiple of 8 and at least 16 bytes (got {slot_bytes})"
            )));
        }
        let slot_words = slot_bytes / 8;
        let slots = (0..slot_count)
            .map(|_| Mutex::new(Word::allocate_zeroed_vec(slot_words).into_boxed_slice()))
            .collect();
        Ok(Self {
            control: RingControl::default(),
            slots,
            slot_words,
        })
    }
}

/// `HeapRegion` のスロットの参照。
#[derive(Debug)]
pub struct HeapSlot<'a>(MutexGuard<'a, Box<[Word]>>);

impl Deref for HeapSlot<'_> {
    type Target = [Word];
    fn deref(&self) -> &[Word] {
        &self.0
    }
}

impl DerefMut for HeapSlot<'_> {
    fn deref_mut(&mut self) -> &mut [Word] {
        &mut self.0
    }
}

impl SharedRegion for HeapRegion {
    type Slot<'a> = HeapSlot<'a>;

    fn control(&self) -> &RingControl {
        &self.control
    }

    fn slot_count(&self) -> usize {
        self.slots.len()
    }

    fn slot_words(&self) -> usize {
        self.slot_words
    }

    fn slot(&self, index: usize) -> HeapSlot<'_> {
        // 毒されたロックは中身（バイト列）を壊さないので、そのまま使う
        HeapSlot(
            self.slots[index]
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

/// リングの使い方の誤り。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RingError {
    #[error("invalid ring layout: {0}")]
    InvalidLayout(String),
    #[error("this region already has a channel")]
    AlreadyAttached,
}

/// 送信の失敗。
#[derive(Debug, Error)]
pub enum SendError {
    /// 受け手が追いついておらず、空きスロットがない。
    #[error("the ring is full")]
    Full,
    /// 受け手が閉じた。
    #[error("the receiver is gone")]
    Disconnected,
    /// 直列化した大きさがスロットに入らない。
    #[error("message of {bytes} bytes does not fit a {slot_bytes}-byte slot")]
    TooLarge { bytes: usize, slot_bytes: usize },
    /// メッセージを組み立てる処理が失敗した。
    #[error("building the message failed: {0}")]
    Build(#[from] capnp::Error),
}

/// 受信の失敗。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RecvError {
    /// 届いているメッセージがない。
    #[error("the ring is empty")]
    Empty,
    /// 送り手が閉じ、残りのメッセージもない。
    #[error("the sender is gone")]
    Disconnected,
}

/// 1 つの領域に 1 組の送り手・受け手を作る。
///
/// # Errors
/// その領域に既にチャネルがある場合。
pub fn channel<R: SharedRegion>(region: Arc<R>) -> Result<(Producer<R>, Consumer<R>), RingError> {
    if region.control().attached.swap(true, Ordering::AcqRel) {
        return Err(RingError::AlreadyAttached);
    }
    let scratch_words = region.slot_words() - SEGMENT_TABLE_BYTES / 8;
    Ok((
        Producer {
            region: region.clone(),
            scratch: Word::allocate_zeroed_vec(scratch_words).into_boxed_slice(),
        },
        Consumer { region },
    ))
}

/// 送り手（1 つだけ）。
pub struct Producer<R: SharedRegion> {
    region: Arc<R>,
    /// メッセージを組み立てる作業領域（スロットからセグメント表を除いた大きさ）。
    scratch: Box<[Word]>,
}

impl<R: SharedRegion> fmt::Debug for Producer<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer")
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl<R: SharedRegion> Producer<R> {
    /// `build` にメッセージを組み立てさせ、次のスロットへコピーして受け手へ公開する。
    /// 戻り値はメッセージのバイト数（セグメント表を含む）。
    ///
    /// `build` が失敗した場合や `TooLarge` の場合、スロットは公開されない。
    ///
    /// # Errors
    /// `Full`・`Disconnected`・`TooLarge`・`Build`。
    pub fn try_send_with<F>(&mut self, build: F) -> Result<usize, SendError>
    where
        F: FnOnce(&mut Builder<ScratchSpaceHeapAllocator<'_>>) -> capnp::Result<()>,
    {
        let control = self.region.control();
        if control.closed.load(Ordering::Acquire) {
            return Err(SendError::Disconnected);
        }
        let slots = self.region.slot_count() as u64;
        let head = control.head.load(Ordering::Relaxed);
        let tail = control.tail.load(Ordering::Acquire);
        if head - tail >= slots {
            return Err(SendError::Full);
        }

        let mut builder = Builder::new(ScratchSpaceHeapAllocator::new(Word::words_to_bytes_mut(
            &mut self.scratch,
        )));
        build(&mut builder)?;
        let segments = builder.get_segments_for_output();
        let slot_bytes = self.region.slot_words() * 8;
        if segments.len() != 1 || segments[0].len() + SEGMENT_TABLE_BYTES > slot_bytes {
            return Err(SendError::TooLarge {
                bytes: serialize::compute_serialized_size_in_words(&builder) * 8,
                slot_bytes,
            });
        }
        let segment = segments[0];
        let words =
            u32::try_from(segment.len() / 8).expect("a slot holds far fewer than 2^32 words");
        let total = SEGMENT_TABLE_BYTES + segment.len();

        let mut slot = self.region.slot((head % slots) as usize);
        let bytes = Word::words_to_bytes_mut(&mut slot);
        bytes[..4].copy_from_slice(&0u32.to_le_bytes());
        bytes[4..SEGMENT_TABLE_BYTES].copy_from_slice(&words.to_le_bytes());
        bytes[SEGMENT_TABLE_BYTES..total].copy_from_slice(segment);
        drop(slot);
        control.head.store(head + 1, Ordering::Release);
        Ok(total)
    }

    /// 受け手がまだ読んでいないメッセージの数。
    #[must_use]
    pub fn pending(&self) -> u64 {
        let control = self.region.control();
        control.head.load(Ordering::Relaxed) - control.tail.load(Ordering::Acquire)
    }
}

impl<R: SharedRegion> Drop for Producer<R> {
    fn drop(&mut self) {
        self.region.control().closed.store(true, Ordering::Release);
    }
}

/// 受け手（1 つだけ）。
#[derive(Debug)]
pub struct Consumer<R: SharedRegion> {
    region: Arc<R>,
}

impl<R: SharedRegion> Consumer<R> {
    /// 次のメッセージを取り出す。返した `Received` を手放すまでスロットは送り手に返らない。
    ///
    /// # Errors
    /// `Empty`、または送り手が閉じて残りもない場合は `Disconnected`。
    pub fn try_recv(&mut self) -> Result<Received<'_, R>, RecvError> {
        let control = self.region.control();
        let tail = control.tail.load(Ordering::Relaxed);
        let head = control.head.load(Ordering::Acquire);
        if tail == head {
            // 閉じたあとに届いた最後のメッセージを取りこぼさないよう、閉鎖を見てから位置を読み直す
            if control.closed.load(Ordering::Acquire)
                && control.head.load(Ordering::Acquire) == tail
            {
                return Err(RecvError::Disconnected);
            }
            return Err(RecvError::Empty);
        }
        let slots = self.region.slot_count() as u64;
        Ok(Received {
            slot: self.region.slot((tail % slots) as usize),
            control,
            next: tail + 1,
        })
    }
}

impl<R: SharedRegion> Drop for Consumer<R> {
    fn drop(&mut self) {
        self.region.control().closed.store(true, Ordering::Release);
    }
}

/// 受け取ったメッセージ。スロットを直接参照する。
pub struct Received<'a, R: SharedRegion + 'a> {
    slot: R::Slot<'a>,
    control: &'a RingControl,
    next: u64,
}

impl<R: SharedRegion> fmt::Debug for Received<'_, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Received")
            .field("sequence", &(self.next - 1))
            .finish_non_exhaustive()
    }
}

impl<R: SharedRegion> Received<'_, R> {
    /// スロットのバイト列（メッセージの後ろには前の内容が残りうる）。
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        Word::words_to_bytes(&self.slot)
    }

    /// スロットのバイト列をそのまま Cap'n Proto のメッセージとして読む（コピーしない）。
    /// 走査量や入れ子の深さは `options` で制限する。
    ///
    /// # Errors
    /// セグメント表やポインタが不正な場合。
    pub fn message(
        &self,
        options: ReaderOptions,
    ) -> capnp::Result<capnp::message::Reader<NoAllocSliceSegments<'_>>> {
        let mut bytes = self.bytes();
        serialize::read_message_from_flat_slice_no_alloc(&mut bytes, options)
    }
}

impl<R: SharedRegion> Drop for Received<'_, R> {
    fn drop(&mut self) {
        self.control.tail.store(self.next, Ordering::Release);
    }
}
