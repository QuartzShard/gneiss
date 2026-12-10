//! AppMessage: key-value messages exchanged with the phone.
//!
//! AppMessage carries small dictionaries between the watch app and its companion on the phone,
//! whether that's PebbleKit JS or a native app. Keys are numbers on the wire, not self-describing
//! like, say, JSON. You name them in `Cargo.toml`, and the build generates a `message_keys`
//! module of typed keys:
//!
//! ```toml
//! [package.metadata.pebble]
//! message_keys = ["Command", "Status", "Minute", "Samples[8]"]
//! ```
//!
//! A plain name becomes a [`SingleKey`]; `Name[N]` becomes an [`ArrayKey`](crate::dict::ArrayKey)
//! for `N` consecutive keys. The bundle's `appinfo.json` lists the same names, so the companion can
//! use them too. Values are read and written through [`dict`](crate::dict).
//!
//! # Receiving
//!
//! Subscribe [`AppMessageService`](crate::service::AppMessageService), choosing the events to
//! deliver with [`SubscribeTo`] and the buffer sizes with [`BufferSizes`]. Each message arrives as
//! an [`AppMessageEvent::Received`], carrying a [`DictHandle`] to read from:
//!
//! ```no_run,standalone_crate
//! # use gneiss::{link::*, service::*};
//! # gneiss::__doctest_slices!();
//! # mod message_keys { pub const Command: gneiss::dict::SingleKey = gneiss::dict::SingleKey::new(0); }
//! #[gneiss::service(AppMessageService<()>, SubscribeTo::RECEIVED, BufferSizes::default(), None)]
//! fn on_message(event: AppMessageEvent, _ctx: Option<&mut ()>) {
//!     if let AppMessageEvent::Received { inbox } = event {
//!         let command = inbox.get::<u8>(message_keys::Command);
//!     }
//! }
//! ```
//!
//! # Sending
//!
//! [`Outbox`] builds a message, which sends when it drops. Only one can be open at a time, so
//! opening fails while a message is still in flight, until its [`AppMessageEvent::Sent`] or
//! [`AppMessageEvent::Failed`] arrives. Open it with [`Outbox::try_open`]:
//!
//! ```no_run,standalone_crate
//! # use gneiss::{link::*, service::*, time::*};
//! # gneiss::__doctest_slices!();
//! # mod message_keys { use gneiss::dict::SingleKey; pub const Status: SingleKey = SingleKey::new(1); pub const Minute: SingleKey = SingleKey::new(2); }
//! #[gneiss::service(TickService, TimeUnits::MINUTES)]
//! fn on_minute(time: DateTime, _changed: TimeUnits) {
//!     let Some(mut outbox) = Outbox::try_open() else {
//!         return; // the last message is still in flight
//!     };
//!     let _ = outbox.set(message_keys::Status, c"tick");
//!     let _ = outbox.set(message_keys::Minute, &i32::from(time.minute()));
//! } // sends here
//! ```
//!
//! Opening rewrites the outbox buffer, which the [`OutboxView`] of a sent or failed message still
//! reads, so `try_open` returns `None` while one is live. To reply from those events, hand the view
//! to [`Outbox::open_after`]. [`Outbox::open`] skips the check, and is `unsafe`.
use core::{ops::Deref, ptr};

use crate::{
	SyncCell,
	dict::{DictHandle, DictionaryError, SingleKey, ToTuple},
	fail::PblUnwrap,
	log, sys,
};

bitflags::bitflags! {
	/// Which AppMessage events to deliver.
	pub struct SubscribeTo : u8 {
		const RECEIVED = 1;
		const DROPPED = 1 << 1;
		const SENT = 1 << 2;
		const FAILED = 1 << 3;
	}
}

/// Something that happened to an incoming or outgoing message.
pub enum AppMessageEvent<'msg> {
	Received {
		inbox: DictHandle<'msg>,
	},
	/// A message arrived but couldn't be delivered, e.g. the inbox was too small.
	Dropped {
		reason: AppMessageError,
	},
	Sent {
		outbox: OutboxView<'msg>,
	},
	Failed {
		outbox: OutboxView<'msg>,
		reason: AppMessageError,
	},
}
impl From<sys::AppMessageResult> for AppMessageError {
	fn from(value: sys::AppMessageResult) -> Self {
		Self::from_bits_retain(value)
	}
}

bitflags::bitflags! {
	/// Why AppMessage failed. Empty means `APP_MSG_OK`.
	pub struct AppMessageError : u16 {
		const SEND_TIMEOUT = sys::AppMessageResult_APP_MSG_SEND_TIMEOUT;
		const SEND_REJECTED = sys::AppMessageResult_APP_MSG_SEND_REJECTED;
		const NOT_CONNECTED = sys::AppMessageResult_APP_MSG_NOT_CONNECTED;
		const APP_NOT_RUNNING = sys::AppMessageResult_APP_MSG_APP_NOT_RUNNING;
		const INVALID_ARGS = sys::AppMessageResult_APP_MSG_INVALID_ARGS;
		const BUSY = sys::AppMessageResult_APP_MSG_BUSY;
		const BUFFER_OVERFLOW = sys::AppMessageResult_APP_MSG_BUFFER_OVERFLOW;
		const ALREADY_RELEASED = sys::AppMessageResult_APP_MSG_ALREADY_RELEASED;
		const CALLBACK_ALREADY_REGISTERED = sys::AppMessageResult_APP_MSG_CALLBACK_ALREADY_REGISTERED;
		const CALLBACK_NOT_REGISTERED = sys::AppMessageResult_APP_MSG_CALLBACK_NOT_REGISTERED;
		const OUT_OF_MEMORY = sys::AppMessageResult_APP_MSG_OUT_OF_MEMORY;
		const CLOSED = sys::AppMessageResult_APP_MSG_CLOSED;
		const INTERNAL_ERROR = sys::AppMessageResult_APP_MSG_INTERNAL_ERROR;
		const INVALID_STATE = sys::AppMessageResult_APP_MSG_INVALID_STATE;
	}
}

/// Inbox and outbox sizes in bytes. Each is clamped to what the firmware allows, and `None` asks
/// for the most it allows.
#[derive(Default, Clone, Copy)]
pub struct BufferSizes {
	pub inbox:  Option<u32>,
	pub outbox: Option<u32>,
}

/// Whether an [`OutboxView`] is live
static VIEWING: SyncCell<bool> = SyncCell::new(false);

/// The message just sent, or that failed to send, read from the outbox buffer. Opening the outbox
/// rewrites that buffer, so [`Outbox::try_open`] returns `None` until this drops.
///
/// Forgetting or otherwise leaking a view makes every later `try_open` return `None`. Don't do
/// that.
pub struct OutboxView<'msg> {
	handle: DictHandle<'msg>,
}

impl OutboxView<'_> {
	/// View the outbox through `ptr`, holding off [`Outbox::try_open`] until the view drops.
	///
	/// # Safety
	/// `ptr` is a valid, non-null outbox `DictionaryIterator` for as long as the view lives, such
	/// as the one the firmware hands its sent or failed handler for the call, and no [`Outbox`] is
	/// open on it.
	pub unsafe fn from_raw(ptr: *mut sys::DictionaryIterator) -> Self {
		VIEWING.set(true);
		Self {
			// SAFETY: passed on
			handle: unsafe { DictHandle::from_raw(ptr) },
		}
	}
}

impl<'msg> Deref for OutboxView<'msg> {
	type Target = DictHandle<'msg>;

	fn deref(&self) -> &DictHandle<'msg> {
		&self.handle
	}
}

impl Drop for OutboxView<'_> {
	fn drop(&mut self) {
		VIEWING.set(false);
	}
}

/// The outbound dictionary; sends on drop (or explicit [`Self::send`]).
pub struct Outbox<'msg> {
	handle: DictHandle<'msg>,
}

impl<'msg> Outbox<'msg> {
	/// Open the outbox after finishing with the view of the message just sent or failed, consuming
	/// it so nothing still reads the buffer opening rewrites. Nothing is in flight while a view is
	/// live, so this always opens.
	pub fn open_after(view: OutboxView<'msg>) -> Outbox<'msg> {
		drop(view);
		// SAFETY: the view was the only reader of the outbox buffer
		unsafe { Self::open() }.pbl_expect(c"outbox open after a view")
	}

	/// Open the outbox. `None` if it is already open or a message is in flight, or while an
	/// [`OutboxView`] is live.
	pub fn try_open() -> Option<Outbox<'msg>> {
		if VIEWING.get() {
			return None;
		}
		// SAFETY: no OutboxView is live, and inbox views read their own buffer
		unsafe { Self::open() }
	}

	/// Open the outbox. `None` if it is already open (there cannot be two live
	/// writers on the one dict).
	/// # Safety
	/// Must not be called while any reference into the outbox dictionary (an
	/// [`OutboxView`] or its `Refs`) is live: `begin` invalidates it.
	/// [`Self::try_open`] checks for one, and [`Self::open_after`] consumes it.
	pub unsafe fn open() -> Option<Outbox<'msg>> {
		// SAFETY: begin() doesn't deref dict_ptr, it replaces it with a pointer to the outbox
		let mut dict_ptr = ptr::null_mut();
		let result = AppMessageError::from_bits_retain(unsafe {
			sys::app_message_outbox_begin(&raw mut dict_ptr)
		});
		if result.is_empty() {
			// SAFETY: APP_MSG_OK, so dict_ptr is a valid outbox iterator for 'msg.
			(!dict_ptr.is_null()).then(|| Outbox {
				handle: unsafe { DictHandle::from_raw(dict_ptr) },
			})
		} else if result.intersects(AppMessageError::BUSY | AppMessageError::INVALID_STATE) {
			log::gneiss_log!(Warn, "Outbox already open");
			None
		} else {
			log::gneiss_log!(
				Error,
				"Unexpected response opening outbox: {:#x}",
				result.bits()
			);
			None
		}
	}

	/// Calls `app_message_outbox_send`.
	/// Equivalent to just dropping it.
	pub fn send(self) {}

	/// Write a value under `key`. Errors carry the raw `DictionaryResult`.
	pub fn set<T: ToTuple + ?Sized>(
		&mut self,
		key: SingleKey,
		value: &T,
	) -> Result<(), DictionaryError> {
		self.handle.set(key, value)
	}
}

impl Drop for Outbox<'_> {
	fn drop(&mut self) {
		// SAFETY: sends the built message; the handle is not used afterward.
		let res = unsafe { AppMessageError::from_bits_retain(sys::app_message_outbox_send()) };
		if !res.is_empty() {
			log::gneiss_log!(Error, "Error on outbox close: {:#x}", res.bits());
		}
	}
}
