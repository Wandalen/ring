//! Composed ring over an SPSC, MPSC, or crossbeam backend behind one API.
//!
//! Part of the ring family's concurrency write path. This is the
//! **composition point**. The crossbeam backend belongs here, behind a cargo
//! feature, alongside the selection between [`ring_spsc`] and [`ring_mpsc`]
//! (-> `docs/decisions/002_crossbeam_queue_is_an_interim_backend_inside_ring_core.md`).
//!
//! # The API is value-shaped, and that is forced rather than chosen
//!
//! The two in-house backends publish through a *slot*: claim a reservation,
//! write in place, let the guard's `Drop` publish. `crossbeam_queue::ArrayQueue`
//! has no such thing. It offers `push( value )` and `pop() -> Option< value >`
//! and nothing else. A slot-shaped uniform API therefore cannot exist across
//! all three backends.
//!
//! So this crate presents a **value-shaped** API. [`Producer::try_push`] takes
//! a `T` and [`Consumer::try_recv`] returns a `T`, and the in-place reservation
//! API stops here. A caller that needs to build a record in the ring's own
//! memory reaches for [`ring_spsc`] or [`ring_mpsc`] directly and gives up the
//! backend swap. That is the trade, and it is not hidden.
//!
//! # What is uniform, and what only looks uniform
//!
//! | Property | [`ring_spsc`] | [`ring_mpsc`] | crossbeam |
//! |---|---|---|---|
//! | Producers permitted | exactly 1 | N | N |
//! | [`Producer::try_clone`] | `None` | `Some` | `Some` |
//! | [`Producer::free_capacity`] | **binding** | advisory | advisory |
//! | Drain order | publication order | per-producer order, interleaved | unspecified |
//! | `OverflowPolicy::DropOldest` | **rejected at construction** | rejected | supported |
//!
//! **`free_capacity` is one signature over two contracts, and the caller cannot
//! see which one it has.** At SPSC a reported `n` means `n` pushes will
//! succeed, because nothing else can take the room. At MPSC and crossbeam
//! another producer may take it between the read and the push. Code written
//! against the binding reading breaks when handed a multi-producer ring, with
//! no signature change and no compiler error. [`Producer::try_clone`] returning
//! `None` is the one machine-checkable way to tell the backends apart.
//!
//! # This crate adds no atomic of its own
//!
//! [`ring_spsc`] asserts zero read-modify-writes across a run, and every
//! publish reaches it through a method here. A counter added in this crate
//! would break that assertion with nothing in `ring_spsc`'s own dependency tree
//! to blame. There is accordingly no `AtomicUsize` anywhere below, and no
//! statistics. Instrumentation belongs in `ring_stats`, which is deliberately
//! not a dependency.
//!
//! ```
//! use ring_config::RingConfig;
//! use ring_core::Ring;
//!
//! let config = RingConfig::new( 8 ).unwrap();
//! let mut ring : Ring< u32 > = Ring::new( &config ).unwrap();
//! let mut ends = ring.ends();
//! let ( mut producer, mut consumer ) = ends.split();
//!
//! producer.try_push( 7 ).unwrap();
//! assert_eq!( consumer.try_recv(), Some( 7 ) );
//! assert_eq!( consumer.try_recv(), None );
//! ```

#![deny(missing_docs)]

use ring_config::RingConfig;
use ring_overflow::{Resolution, would_resolve};
use ring_slot::TypedSlot;
use ring_types::{Capacity, OverflowPolicy, PushBatchOutcome, PushOutcome, RingError};

/// Which implementation is beneath the API.
///
/// Reported by [`Ring::backend`] so a caller can recover the contract it was
/// given. The module documentation lists the differences the uniform API cannot
/// express, and this is how a caller learns which column applies.
///
/// ```
/// use ring_config::RingConfig;
/// use ring_core::{ Backend, Ring };
///
/// let one = RingConfig::new( 8 ).unwrap();
/// let many = RingConfig::new( 8 ).unwrap().with_producers( 4 );
///
/// assert_eq!( Ring::< u8 >::new( &one ).unwrap().backend(), Backend::Spsc );
/// assert_eq!( Ring::< u8 >::new( &many ).unwrap().backend(), Backend::Mpsc );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
  /// [`ring_spsc`]: one producer, binding `free_capacity`, no RMW in the path.
  Spsc,
  /// [`ring_mpsc`]: many producers, advisory `free_capacity`.
  Mpsc,
  /// `crossbeam_queue::ArrayQueue`, the interim backend.
  #[cfg(feature = "crossbeam")]
  Crossbeam,
}

/// The storage, owning whichever backend the configuration selected.
///
/// Split into ends with [`ends`](Self::ends), which mirrors [`ring_mpsc`]'s own
/// two-step shape. The intermediate step exists because `ring_mpsc`'s producer
/// is `Copy`. Its handles borrow from a value that must outlive them both, and
/// a one-step `split` cannot name that lifetime. Using the same shape for every
/// backend keeps the API uniform.
#[derive(Debug)]
pub struct Ring<T> {
  storage: Storage<T>,
  overflow: OverflowPolicy,
}

#[derive(Debug)]
enum Storage<T> {
  Spsc(ring_spsc::Ring<TypedSlot<T>>),
  Mpsc(ring_mpsc::Ring<TypedSlot<T>>),
  #[cfg(feature = "crossbeam")]
  Crossbeam(crossbeam_queue::ArrayQueue<T>, Capacity),
}

impl<T: Send> Ring<T> {
  /// Build a ring, selecting the backend from the configuration.
  ///
  /// [`RingConfig::is_multi_producer`] chooses between [`ring_spsc`] and
  /// [`ring_mpsc`]. `new_crossbeam` selects the crossbeam backend, not a config
  /// field, because crossbeam is a build-time opt-in and not a property of the
  /// workload. For the same reason the method is named here but not linked.
  /// Under default features there is no such method to link to, and rustdoc
  /// reports the dangling reference as an error.
  ///
  /// # Errors
  ///
  /// [`RingError::PolicyUnsupported`] for `OverflowPolicy::DropOldest`, which neither
  /// in-house backend can honour. Evicting an unread record contradicts the
  /// exactly-once delivery both of them guarantee. Rejecting it here, at
  /// construction, is deliberate. The alternative is a `try_push` that silently
  /// behaves as `DropNewest`, and a caller who never learns the policy was not
  /// applied.
  ///
  /// ```
  /// use ring_config::RingConfig;
  /// use ring_core::Ring;
  /// use ring_types::{ OverflowPolicy, RingError };
  ///
  /// let evicting = RingConfig::new( 8 ).unwrap().with_overflow( OverflowPolicy::DropOldest );
  /// assert_eq!( Ring::< u8 >::new( &evicting ).unwrap_err(), RingError::PolicyUnsupported );
  /// ```
  pub fn new(config: &RingConfig) -> Result<Self, RingError> {
    if config.overflow() == OverflowPolicy::DropOldest {
      return Err(RingError::PolicyUnsupported);
    }

    // A `match` rather than `if`/`else`: under the family's brace style the
    // `else` keyword lands on a line of its own, which `llvm-cov` reads as
    // an uncovered region. Measured in `tests/manual/readme.md` C4.
    let storage = match config.is_multi_producer() {
      true => Storage::Mpsc(ring_mpsc::Ring::with_config(config)),
      false => Storage::Spsc(ring_spsc::Ring::with_config(config)),
    };

    Ok(Self {
      storage,
      overflow: config.overflow(),
    })
  }

  /// Build a ring on the crossbeam backend, whatever the configuration's
  /// producer count says.
  ///
  /// This is the crossbeam backend's entry point. It accepts
  /// `OverflowPolicy::DropOldest` where [`new`](Self::new) refuses it, because
  /// `ArrayQueue::force_push` does exactly that, the one capability the
  /// in-house rings deliberately lack.
  ///
  /// # Errors
  ///
  /// None currently. The signature matches [`new`](Self::new) so the two are
  /// interchangeable at a call site, which is the point of a swappable
  /// backend.
  #[cfg(feature = "crossbeam")]
  pub fn new_crossbeam(config: &RingConfig) -> Result<Self, RingError> {
    Ok(Self {
      storage: Storage::Crossbeam(crossbeam_queue::ArrayQueue::new(config.capacity().get()), config.capacity()),
      overflow: config.overflow(),
    })
  }

  /// Which implementation is beneath this ring.
  #[must_use]
  pub const fn backend(&self) -> Backend {
    match self.storage {
      Storage::Spsc(_) => Backend::Spsc,
      Storage::Mpsc(_) => Backend::Mpsc,
      #[cfg(feature = "crossbeam")]
      Storage::Crossbeam(..) => Backend::Crossbeam,
    }
  }

  /// The ring's capacity in records.
  #[must_use]
  pub fn capacity(&self) -> Capacity {
    match &self.storage {
      Storage::Spsc(ring) => ring.capacity(),
      Storage::Mpsc(ring) => ring.capacity(),
      // The validated `Capacity` is carried in the variant rather than rebuilt
      // from `ArrayQueue::capacity`. Rebuilding it re-ran this crate's only
      // fallible validation inside an infallible accessor, so a backend that
      // ever rounded its capacity would turn `ring.capacity()` into a panic.
      #[cfg(feature = "crossbeam")]
      Storage::Crossbeam(_, capacity) => *capacity,
    }
  }

  /// The overflow policy a full ring will apply.
  #[must_use]
  pub const fn overflow(&self) -> OverflowPolicy {
    self.overflow
  }

  /// Borrow the ring for splitting.
  pub fn ends(&mut self) -> Ends<'_, T> {
    Ends {
      inner: EndsInner::of(&mut self.storage),
      overflow: self.overflow,
    }
  }
}

/// A borrow of a [`Ring`], from which the two ends are taken.
#[derive(Debug)]
pub struct Ends<'a, T> {
  inner: EndsInner<'a, T>,
  overflow: OverflowPolicy,
}

#[derive(Debug)]
enum EndsInner<'a, T> {
  Spsc(&'a mut ring_spsc::Ring<TypedSlot<T>>),
  // Boxed: `ring_mpsc::Ends` holds a `Claimer` over the ring's
  // 64-byte-aligned claim cursor, so the unboxed variant is ~256 bytes against
  // this one's 8 (`clippy::large_enum_variant`). One allocation on the cold
  // `ends()` path; the hot `Producer`/`Consumer` paths never touch it.
  Mpsc(Box<ring_mpsc::Ends<'a, TypedSlot<T>>>),
  #[cfg(feature = "crossbeam")]
  Crossbeam(&'a crossbeam_queue::ArrayQueue<T>),
}

impl<'a, T: Send> EndsInner<'a, T> {
  fn of(storage: &'a mut Storage<T>) -> Self {
    match storage {
      Storage::Spsc(ring) => Self::Spsc(ring),
      Storage::Mpsc(ring) => Self::Mpsc(Box::new(ring.ends())),
      #[cfg(feature = "crossbeam")]
      Storage::Crossbeam(queue, _) => Self::Crossbeam(queue),
    }
  }
}

impl<'a, T: Send> Ends<'a, T> {
  /// Take the two ends.
  ///
  /// One producer and one consumer, always. Additional producers come from
  /// [`Producer::try_clone`], which reports the backend's cardinality rather
  /// than assuming it.
  pub fn split(&'a mut self) -> (Producer<'a, T>, Consumer<'a, T>) {
    let overflow = self.overflow;

    match &mut self.inner {
      EndsInner::Spsc(ring) => {
        let (producer, consumer) = ring.split();
        (
          Producer {
            inner: ProducerInner::Spsc(producer),
            overflow,
          },
          Consumer {
            inner: ConsumerInner::Spsc(consumer),
          },
        )
      }
      EndsInner::Mpsc(ends) => {
        let (producer, consumer) = ends.split();
        (
          Producer {
            inner: ProducerInner::Mpsc(producer),
            overflow,
          },
          Consumer {
            inner: ConsumerInner::Mpsc(consumer),
          },
        )
      }
      #[cfg(feature = "crossbeam")]
      EndsInner::Crossbeam(queue) => (
        Producer {
          inner: ProducerInner::Crossbeam(queue),
          overflow,
        },
        Consumer {
          inner: ConsumerInner::Crossbeam(queue),
        },
      ),
    }
  }
}

/// The writing end.
///
/// Not `Clone`. Cardinality is the backend's to decide, so a caller requests an
/// extra producer through [`try_clone`](Self::try_clone), which can refuse.
#[derive(Debug)]
pub struct Producer<'a, T> {
  inner: ProducerInner<'a, T>,
  overflow: OverflowPolicy,
}

#[derive(Debug)]
enum ProducerInner<'a, T> {
  Spsc(ring_spsc::Producer<'a, TypedSlot<T>>),
  Mpsc(ring_mpsc::Producer<'a, TypedSlot<T>>),
  #[cfg(feature = "crossbeam")]
  Crossbeam(&'a crossbeam_queue::ArrayQueue<T>),
}

impl<'a, T: Send> Producer<'a, T> {
  /// Publish one record, or hand it back.
  ///
  /// Never blocks. On a full ring the configured [`OverflowPolicy`] decides:
  /// `Fail` returns the record, `DropNewest` discards it and reports
  /// [`PushOutcome::DroppedIncoming`], and `DropOldest` evicts the oldest
  /// unread record and reports [`PushOutcome::EvictedOldest`]. A push that put
  /// the record in without evicting anything reports [`PushOutcome::Stored`].
  /// `DropOldest` cannot arrive through [`Ring::new`], which refuses it;
  /// `Ring::new_crossbeam`, which exists only under the `crossbeam` feature, is
  /// the only path that accepts it. Without that feature the policy has no
  /// path at all, which is why the name is not a link.
  ///
  /// # Errors
  ///
  /// The record itself, under `OverflowPolicy::Fail`, when the ring is full.
  /// Returning the value rather than a unit error makes a refusal recoverable
  /// without a copy.
  ///
  /// # Pitfall: the outcome is the kept-or-dropped signal, not `Ok`
  ///
  /// **Trap.** Treating every `Ok` as a record the ring holds.
  ///
  /// **Failure.** Under [`OverflowPolicy::DropNewest`], a dropped incoming
  /// record still returns `Ok`, carrying
  /// [`PushOutcome::DroppedIncoming`]. A publisher tallying `Ok`s reports
  /// throughput it did not achieve, and only a consumer-side count shows the
  /// gap. Under [`OverflowPolicy::DropOldest`], `Ok` carries
  /// [`PushOutcome::EvictedOldest`]: the incoming record is in, and an older
  /// unread one is gone.
  ///
  /// **Mitigation.** Call [`PushOutcome::is_kept`] on the outcome. Under the
  /// default [`OverflowPolicy::Fail`], `Ok` always means kept because a full
  /// ring returns the record in `Err`.
  ///
  /// ```
  /// use ring_config::RingConfig;
  /// use ring_core::Ring;
  /// use ring_types::{ OverflowPolicy, PushOutcome };
  ///
  /// let config = RingConfig::new( 2 ).unwrap();
  /// let mut ring : Ring< u8 > = Ring::new( &config ).unwrap();
  /// let mut ends = ring.ends();
  /// let ( mut producer, _consumer ) = ends.split();
  ///
  /// assert_eq!( producer.try_push( 1 ), Ok( PushOutcome::Stored ) );
  /// assert_eq!( producer.try_push( 2 ), Ok( PushOutcome::Stored ) );
  /// assert_eq!( producer.try_push( 3 ), Err( 3 ), "the record comes back" );
  /// ```
  pub fn try_push(&mut self, record: T) -> Result<PushOutcome, T> {
    let refused = match &mut self.inner {
      ProducerInner::Spsc(producer) => producer.try_push(record),
      ProducerInner::Mpsc(producer) => {
        // Claim before consuming the record. `ring_mpsc::Producer::push` takes
        // the value and returns `Result< Seq, RingError >`, so on a full ring
        // the record is dropped inside it and cannot be handed back, which
        // this signature promises to do. Claiming first moves the refusal ahead
        // of the move, so the record survives it.
        match producer.claim() {
          Ok(mut reserved) => {
            let displaced = reserved.set(record);
            // A release build drops `displaced` here without a signal. If a freshly
            // claimed slot still held a record, that record is lost. The assert
            // stays until `ring_slot` offers a reservation type known to be empty.
            debug_assert!(displaced.is_none(), "a claimed slot held a record");
            Ok(())
          }
          Err(_) => Err(record),
        }
      }
      #[cfg(feature = "crossbeam")]
      ProducerInner::Crossbeam(queue) => {
        if self.overflow == OverflowPolicy::DropOldest {
          return match queue.force_push(record) {
            Some(_evicted) => Ok(PushOutcome::EvictedOldest),
            None => Ok(PushOutcome::Stored),
          };
        }
        queue.push(record)
      }
    };

    match refused {
      Ok(()) => Ok(PushOutcome::Stored),
      Err(record) => match would_resolve(self.overflow) {
        Resolution::DroppedIncoming => Ok(PushOutcome::DroppedIncoming),
        Resolution::EvictedOldest | Resolution::Refused => Err(record),
      },
    }
  }

  /// Publish as many of `records` as the ring will take, and hand back the one
  /// it refused.
  ///
  /// The same refusal rule as [`Self::try_push`]: `Err` carries what did not go
  /// in. `Ok( outcome )` means nothing was refused and the iterator ran dry, or
  /// the budget ran out in the bounded form.
  ///
  /// Partial acceptance is the normal case. An all-or-nothing contract would
  /// need a rollback the ring cannot offer cheaply, so the records before the
  /// refusal stay published.
  ///
  /// [`PushBatchOutcome`] counts each [`PushOutcome`] separately. Under a
  /// dropping policy a full ring does not refuse, so `offered()` counts every
  /// processed record while [`PushBatchOutcome::kept`] counts only those the
  /// ring took.
  ///
  /// # Errors
  ///
  /// `( outcome, record )` under [`OverflowPolicy::Fail`], when the records in
  /// `outcome` went in and then the ring refused `record`. The record comes back
  /// intact and the iterator resumes after it, so `record` followed by whatever
  /// the iterator still yields is everything this call did not publish, in
  /// order. The call takes at most one record past what fits. The refused
  /// record is in none of the outcome counts.
  ///
  /// # Invariant: a refused batch push drops no record, on every backend
  ///
  /// The refused record, followed by whatever the iterator still yields, is
  /// everything the call did not publish. The loop is built on
  /// [`Self::try_push`]'s refusal alone, so it holds wherever `try_push` hands a
  /// record back and needs nothing of its own from any backend.
  ///
  /// **Excluded.** Records an overflow policy discards rather than refuses.
  /// [`OverflowPolicy::DropNewest`] drops the incoming record and crossbeam's
  /// [`OverflowPolicy::DropOldest`] evicts the oldest, both inside `try_push`,
  /// which reports the outcome rather than refusing. The pitfall below covers
  /// the count that results.
  ///
  /// **Enforced by.** `a_refused_batch_push_drops_no_record_on_every_backend`,
  /// with a payload that counts its own drops, and
  /// `a_partial_batch_push_reports_its_count_and_hands_back_the_refused_record`,
  /// which checks the record and the iterator's position as well as the count.
  ///
  /// # Pitfall: under `DropNewest` the kept count is not the offered count
  ///
  /// **Trap.** Reading the batch outcome's offered count as how many records
  /// the ring kept, and expecting the call to stop when the ring is full.
  ///
  /// **Failure.** Under [`OverflowPolicy::DropNewest`] a full ring never
  /// refuses. [`Self::try_push`] reports a discarded record as
  /// `Ok(PushOutcome::DroppedIncoming)`, so this drains the whole iterator and
  /// counts every discarded record in `offered()`. An endless iterator never
  /// returns.
  ///
  /// **Mitigation.** Read [`PushBatchOutcome::kept`], which excludes the
  /// dropped incoming records. Under the default [`OverflowPolicy::Fail`] the
  /// offered and kept counts are equal, and the refused record comes back.
  /// Otherwise bound the call itself with [`Self::try_push_batch_bounded`].
  ///
  /// ```
  /// use ring_config::RingConfig;
  /// use ring_core::Ring;
  ///
  /// let config = RingConfig::new( 2 ).unwrap();
  /// let mut ring : Ring< u8 > = Ring::new( &config ).unwrap();
  /// let mut ends = ring.ends();
  /// let ( mut producer, _consumer ) = ends.split();
  ///
  /// let mut records = [ 1, 2, 3, 4 ].into_iter();
  /// let ( outcome, refused ) = producer.try_push_batch( &mut records ).unwrap_err();
  /// assert_eq!( outcome.kept(), 2 );
  /// assert_eq!( refused, 3, "record 3 comes back" );
  /// assert_eq!( records.next(), Some( 4 ), "and the iterator resumes after it" );
  /// ```
  pub fn try_push_batch(&mut self, records: &mut impl Iterator<Item = T>) -> Result<PushBatchOutcome, (PushBatchOutcome, T)> {
    self.try_push_batch_bounded(records, usize::MAX)
  }

  /// Publish at most `max` of `records`, then hand control back even if the
  /// iterator has more to give.
  ///
  /// The bounded form of [`Self::try_push_batch`], for a caller that owes its
  /// scheduler a per-call budget: the loop stops after `max` records taken
  /// from the iterator, refused or not, so a batch can no longer run longer
  /// than the caller budgeted for, and an endless iterator becomes a bounded
  /// wait. [`Self::try_push_batch`] is this call with no budget.
  ///
  /// The refusal rule is unchanged: `Err` carries what did not go in, and
  /// `Ok( outcome )` means the budget or the iterator ran out, whichever came
  /// first — never that the ring is drained. `max` of `0` takes nothing and
  /// returns `Ok( PushBatchOutcome::ZERO )` without reading the iterator.
  ///
  /// The budget bounds the *wait*, not the *loss*. Under a dropping policy a
  /// full ring still discards inside [`Self::try_push`] and reports the outcome,
  /// so `offered()` still counts records the ring did not keep, exactly as
  /// [`Self::try_push_batch`]'s pitfall describes.
  ///
  /// # Errors
  ///
  /// `( outcome, record )` under `OverflowPolicy::Fail`, when the records in
  /// `outcome` went in and then the ring refused `record`. The record comes back
  /// intact and the iterator resumes after it, exactly as
  /// [`Self::try_push_batch`]. The budget never takes a record past the
  /// refusal.
  ///
  /// # Invariant: a bounded batch push takes at most `max` records
  ///
  /// Whatever the policy and whatever the ring's state, the iterator is left
  /// holding everything past the `max` records this call took. The loop is
  /// [`Self::try_push_batch`]'s loop behind a `Take`, so the refusal protocol
  /// is the same one `try_push_batch` documents and its tests enforce.
  ///
  /// **Enforced by.**
  /// `a_bounded_batch_push_stops_at_the_budget_with_an_endless_iterator`,
  /// which drives the call from an iterator that never runs dry;
  /// `a_bounded_batch_push_keeps_the_refusal_protocol`, which pins the count,
  /// the handed-back record and the iterator's position under a budget;
  /// `a_bounded_batch_push_leaves_the_rest_of_the_iterator` and
  /// `a_zero_budget_takes_nothing_from_the_iterator`, which pin what the
  /// iterator still holds on an early return.
  ///
  /// ```
  /// use ring_config::RingConfig;
  /// use ring_core::Ring;
  ///
  /// let config = RingConfig::new( 4 ).unwrap();
  /// let mut ring : Ring< u8 > = Ring::new( &config ).unwrap();
  /// let mut ends = ring.ends();
  /// let ( mut producer, _consumer ) = ends.split();
  ///
  /// // An endless source: the budget, not the ring, ends the call.
  /// let mut endless = core::iter::repeat( 7 );
  /// let outcome = producer.try_push_batch_bounded( &mut endless, 3 ).unwrap();
  /// assert_eq!( outcome.stored(), 3 );
  /// assert_eq!( producer.free_capacity(), 1, "three of four slots went in" );
  /// ```
  pub fn try_push_batch_bounded(
    &mut self,
    records: &mut impl Iterator<Item = T>,
    max: usize,
  ) -> Result<PushBatchOutcome, (PushBatchOutcome, T)> {
    let mut outcome = PushBatchOutcome::ZERO;

    for record in records.by_ref().take(max) {
      match self.try_push(record) {
        Ok(push_outcome) => outcome.record(push_outcome),
        Err(refused) => return Err((outcome, refused)),
      }
    }

    Ok(outcome)
  }

  /// Another handle onto the same ring, where the backend permits one.
  ///
  /// `None` at SPSC cardinality. A second producer there is a data race that
  /// no signature would reveal, so refusing is the API's only honest answer.
  /// This is also the one machine-checkable way to tell which
  /// `free_capacity` contract applies.
  ///
  /// ```
  /// use ring_config::RingConfig;
  /// use ring_core::Ring;
  ///
  /// let one = RingConfig::new( 8 ).unwrap();
  /// let mut ring : Ring< u8 > = Ring::new( &one ).unwrap();
  /// let mut ends = ring.ends();
  /// let ( producer, _consumer ) = ends.split();
  /// assert!( producer.try_clone().is_none(), "SPSC permits exactly one producer" );
  /// ```
  #[must_use]
  pub fn try_clone(&self) -> Option<Producer<'a, T>> {
    match &self.inner {
      ProducerInner::Spsc(_) => None,
      ProducerInner::Mpsc(producer) => Some(Producer {
        inner: ProducerInner::Mpsc(*producer),
        overflow: self.overflow,
      }),
      #[cfg(feature = "crossbeam")]
      ProducerInner::Crossbeam(queue) => Some(Producer {
        inner: ProducerInner::Crossbeam(queue),
        overflow: self.overflow,
      }),
    }
  }

  /// Room for at least this many more records.
  ///
  /// **Binding at SPSC, advisory at MPSC and crossbeam.** This is the asymmetry
  /// the uniform API cannot express. Use [`try_clone`](Self::try_clone) to
  /// learn which reading applies, or treat every reading as advisory and let
  /// [`try_push`](Self::try_push) be the authority, which is always correct.
  #[must_use]
  pub fn free_capacity(&self) -> usize {
    match &self.inner {
      ProducerInner::Spsc(producer) => producer.free_capacity(),
      ProducerInner::Mpsc(producer) => producer.free_capacity(),
      #[cfg(feature = "crossbeam")]
      ProducerInner::Crossbeam(queue) => queue.capacity() - queue.len(),
    }
  }

  /// Whether the ring has no room, by the same reading as
  /// [`free_capacity`](Self::free_capacity).
  ///
  /// **Binding at SPSC, advisory at MPSC and crossbeam.** It inherits that
  /// asymmetry rather than resolving it, so at MPSC a reported `true` can be
  /// false by the time the caller branches on it. Let
  /// [`try_push`](Self::try_push) be the authority, which is always correct.
  #[must_use]
  pub fn is_full(&self) -> bool {
    self.free_capacity() == 0
  }
}

/// The reading end.
///
/// Exactly one exists per ring on every backend, so unlike [`Producer`] there
/// is no cardinality question and no `try_clone`.
#[derive(Debug)]
pub struct Consumer<'a, T> {
  inner: ConsumerInner<'a, T>,
}

#[derive(Debug)]
enum ConsumerInner<'a, T> {
  Spsc(ring_spsc::Consumer<'a, TypedSlot<T>>),
  Mpsc(ring_mpsc::Consumer<'a, TypedSlot<T>>),
  #[cfg(feature = "crossbeam")]
  Crossbeam(&'a crossbeam_queue::ArrayQueue<T>),
}

impl<T: Send> Consumer<'_, T> {
  /// Take the next record, if one is published.
  ///
  /// `Option`, not `Result`, because "nothing available" is the normal state of
  /// a ring drained at a barrier. Modelling it as an error makes every caller
  /// unwrap a non-failure.
  pub fn try_recv(&mut self) -> Option<T> {
    match &mut self.inner {
      ConsumerInner::Spsc(consumer) => {
        let mut batch = consumer.drain_up_to(1);
        batch.get_mut(0).and_then(TypedSlot::take)
      }
      ConsumerInner::Mpsc(consumer) => {
        let mut batch = consumer.drain_up_to(1);
        batch.get_mut(0).and_then(TypedSlot::take)
      }
      #[cfg(feature = "crossbeam")]
      ConsumerInner::Crossbeam(queue) => queue.pop(),
    }
  }

  /// Move everything currently published into `out`, and report how many.
  ///
  /// Bounded, so it terminates under a live producer. At SPSC and crossbeam the
  /// bound is what was published when the call began. At MPSC there is no
  /// snapshot. [`ring_mpsc::Consumer::drain`] scans forward at most one capacity
  /// and stops at the first slot a producer has claimed but not yet published,
  /// so records published past it wait for the next call.
  ///
  /// ```
  /// use ring_config::RingConfig;
  /// use ring_core::Ring;
  ///
  /// let config = RingConfig::new( 8 ).unwrap();
  /// let mut ring : Ring< u8 > = Ring::new( &config ).unwrap();
  /// let mut ends = ring.ends();
  /// let ( mut producer, mut consumer ) = ends.split();
  ///
  /// let outcome = producer.try_push_batch( &mut [ 1, 2, 3 ].into_iter() ).unwrap();
  /// assert_eq!( outcome.stored(), 3 );
  ///
  /// let mut out = Vec::new();
  /// assert_eq!( consumer.try_recv_batch( &mut out ), 3 );
  /// assert_eq!( out, [ 1, 2, 3 ] );
  /// ```
  #[must_use]
  pub fn try_recv_batch(&mut self, out: &mut Vec<T>) -> usize {
    match &mut self.inner {
      ConsumerInner::Spsc(consumer) => {
        let mut batch = consumer.drain();
        let len = batch.len();
        out.extend((0..len).filter_map(|offset| batch.get_mut(offset).and_then(TypedSlot::take)));
        len
      }
      ConsumerInner::Mpsc(consumer) => {
        let mut batch = consumer.drain();
        let len = batch.len();
        out.extend((0..len).filter_map(|offset| batch.get_mut(offset).and_then(TypedSlot::take)));
        len
      }
      #[cfg(feature = "crossbeam")]
      ConsumerInner::Crossbeam(queue) => {
        // Bounded by the length read once, up front, and not by `pop` returning
        // `None`, which under a live producer may never happen.
        let len = queue.len();
        let taken = (0..len).filter_map(|_| queue.pop()).collect::<Vec<_>>();
        let taken_len = taken.len();
        out.extend(taken);
        taken_len
      }
    }
  }

  /// How many records are waiting, at least.
  ///
  /// A lower bound on every backend: it may grow between this read and the
  /// next drain. It never shrinks on its own, since this is the only consumer
  /// and producers only add. Unlike
  /// [`Producer::free_capacity`](Producer::free_capacity), the reading does not
  /// depend on the backend. Let [`try_recv`](Self::try_recv) be the authority,
  /// which is always correct.
  #[must_use]
  pub fn len(&self) -> usize {
    match &self.inner {
      ConsumerInner::Spsc(consumer) => consumer.available(),
      ConsumerInner::Mpsc(consumer) => consumer.available(),
      #[cfg(feature = "crossbeam")]
      ConsumerInner::Crossbeam(queue) => queue.len(),
    }
  }

  /// Whether nothing is waiting, by the same reading as [`len`](Self::len).
  ///
  /// A reported `false` holds until this consumer drains. A reported `true` can
  /// be false the instant a producer on another thread publishes, on every
  /// backend.
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }
}
