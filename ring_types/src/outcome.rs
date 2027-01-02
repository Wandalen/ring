//! What a push did with the record it was handed.
//!
//! These are the vocabulary types for the success side of a push. `ring_core`
//! produces them, the wrappers above it forward them, and a caller reads them
//! to tell a stored record from one an overflow policy discarded or evicted.

/// What a successful push did with its incoming record.
///
/// Returned by `ring_core::Producer::try_push` on `Ok`, and through every
/// wrapper that forwards it. A refused push does not produce one: it returns
/// the record in `Err`, because under [`crate::OverflowPolicy::Fail`] nothing
/// was stored or dropped.
///
/// ```
/// use ring_types::PushOutcome;
/// assert!( PushOutcome::Stored.is_kept() );
/// assert!( !PushOutcome::DroppedIncoming.is_kept() );
/// assert!( PushOutcome::EvictedOldest.is_kept() );
/// ```
// Deliberately no `Default`. A push outcome describes something that happened;
// a default would be a value no push produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PushOutcome {
  /// The incoming record is stored in the ring and nothing was lost.
  Stored,
  /// The ring was full under [`crate::OverflowPolicy::DropNewest`]; the
  /// incoming record was discarded and the ring's contents are unchanged.
  DroppedIncoming,
  /// The ring was full under [`crate::OverflowPolicy::DropOldest`]; the oldest
  /// unread record was discarded and the incoming record was stored in its
  /// place.
  EvictedOldest,
}

impl PushOutcome {
  /// Every variant, in discriminant order.
  ///
  /// ```
  /// use ring_types::PushOutcome;
  /// assert_eq!( PushOutcome::ALL.len(), 3 );
  /// assert!( PushOutcome::ALL.contains( &PushOutcome::DroppedIncoming ) );
  /// ```
  pub const ALL: [Self; 3] = [Self::Stored, Self::DroppedIncoming, Self::EvictedOldest];

  /// Whether the incoming record is now in the ring.
  ///
  /// True for [`PushOutcome::Stored`] and [`PushOutcome::EvictedOldest`], which
  /// accepted the arrival, and false only for [`PushOutcome::DroppedIncoming`].
  /// This is the kept-or-dropped bit a caller needs without having to know the
  /// configured policy.
  ///
  /// ```
  /// use ring_types::PushOutcome;
  /// assert_eq!( PushOutcome::ALL.iter().filter( | o | o.is_kept() ).count(), 2 );
  /// ```
  #[must_use]
  pub const fn is_kept(self) -> bool {
    match self {
      Self::Stored | Self::EvictedOldest => true,
      Self::DroppedIncoming => false,
    }
  }

  /// Whether the push destroyed a record, either the incoming one or an older
  /// queued one.
  ///
  /// ```
  /// use ring_types::PushOutcome;
  /// assert!( !PushOutcome::Stored.lost_an_item() );
  /// assert!( PushOutcome::DroppedIncoming.lost_an_item() );
  /// assert!( PushOutcome::EvictedOldest.lost_an_item() );
  /// ```
  #[must_use]
  pub const fn lost_an_item(self) -> bool {
    match self {
      Self::DroppedIncoming | Self::EvictedOldest => true,
      Self::Stored => false,
    }
  }
}

/// What a batch push did with the records it took from the iterator.
///
/// Returned by `ring_core::Producer::try_push_batch` and
/// `try_push_batch_bounded` on both the `Ok` and the `Err` side, and forwarded
/// by the wrappers above them. On `Err`, the counts describe the records
/// processed before the refusal; the refused record itself is handed back
/// beside this value and is in none of the counts.
///
/// A batch is counted by outcome rather than returned as one number, because
/// one number cannot say how many records were kept once a dropping policy is
/// in play.
///
/// ```
/// use ring_types::{ PushBatchOutcome, PushOutcome };
///
/// let mut outcome = PushBatchOutcome::ZERO;
/// outcome.record( PushOutcome::Stored );
/// outcome.record( PushOutcome::DroppedIncoming );
///
/// assert_eq!( outcome.offered(), 2 );
/// assert_eq!( outcome.kept(), 1 );
/// assert_eq!( outcome.dropped_incoming(), 1 );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PushBatchOutcome {
  stored: usize,
  dropped_incoming: usize,
  evicted_oldest: usize,
}

impl PushBatchOutcome {
  /// No records processed.
  pub const ZERO: Self = Self {
    stored: 0,
    dropped_incoming: 0,
    evicted_oldest: 0,
  };

  /// How many incoming records were stored without losing an older one.
  #[must_use]
  pub const fn stored(self) -> usize {
    self.stored
  }

  /// How many incoming records were discarded under
  /// [`crate::OverflowPolicy::DropNewest`].
  #[must_use]
  pub const fn dropped_incoming(self) -> usize {
    self.dropped_incoming
  }

  /// How many incoming records were stored by evicting the oldest unread one
  /// under [`crate::OverflowPolicy::DropOldest`].
  #[must_use]
  pub const fn evicted_oldest(self) -> usize {
    self.evicted_oldest
  }

  /// How many incoming records the ring took: [`stored`](Self::stored) plus
  /// [`evicted_oldest`](Self::evicted_oldest).
  ///
  /// This is the kept count, and unlike a bare accepted count it excludes the
  /// records a `DropNewest` policy discarded.
  #[must_use]
  pub const fn kept(self) -> usize {
    self.stored.saturating_add(self.evicted_oldest)
  }

  /// How many records this batch took from the iterator, refused record
  /// excluded: every recorded outcome, kept or dropped.
  #[must_use]
  pub const fn offered(self) -> usize {
    self
      .stored
      .saturating_add(self.dropped_incoming)
      .saturating_add(self.evicted_oldest)
  }

  /// Add one single-push outcome to the tally.
  ///
  /// ```
  /// use ring_types::{ PushBatchOutcome, PushOutcome };
  /// let mut batch = PushBatchOutcome::ZERO;
  /// batch.record( PushOutcome::EvictedOldest );
  /// assert_eq!( batch.evicted_oldest(), 1 );
  /// assert_eq!( batch.kept(), 1 );
  /// ```
  pub fn record(&mut self, outcome: PushOutcome) {
    match outcome {
      PushOutcome::Stored => self.stored = self.stored.saturating_add(1),
      PushOutcome::DroppedIncoming => self.dropped_incoming = self.dropped_incoming.saturating_add(1),
      PushOutcome::EvictedOldest => self.evicted_oldest = self.evicted_oldest.saturating_add(1),
    }
  }

  /// Add another batch's counts to this one.
  pub fn merge(&mut self, other: Self) {
    self.stored = self.stored.saturating_add(other.stored);
    self.dropped_incoming = self.dropped_incoming.saturating_add(other.dropped_incoming);
    self.evicted_oldest = self.evicted_oldest.saturating_add(other.evicted_oldest);
  }
}
