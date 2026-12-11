//! Speech to text. The firmware records it on its own dictation screen, and the phone transcribes it.
//!
//! [`UiQueue::dictate_into`] hands the outcome to a handler running on a window, and
//! [`UiQueue::dictate`] to one that needs no window. Either way the handler gets a [`UiQueue`], to
//! push a window with the result or to dictate again. An action menu's actions have the same two on
//! their [`ActionCtx`](crate::ui::ActionCtx).
//!
//! ```no_run
//! # extern crate alloc;
//! # use core::ffi::CStr;
//! # use gneiss::{dictation::{DictationError, DictationStyle}, ui::*};
//! # static NOTE: StaticWindow<Note> = StaticWindow::new();
//! # struct Note { text: TextLayer<HeapText> }
//! # impl Layout for Note {
//! #     fn load(_: &mut WindowCtx<'_>) -> Self { unimplemented!() }
//! # }
//! fn dictated(
//!     note: Option<&mut Note>,
//!     _: &mut WindowCtx<'_>,
//!     outcome: Result<&CStr, DictationError>,
//!     queue: &mut UiQueue<'_>,
//! ) {
//!     match outcome {
//!         Ok(text) => {
//!             if let Some(note) = note {
//!                 note.text.set_text(HeapText::from(text));
//!             }
//!         }
//!         Err(DictationError::NoSpeechDetected) => {
//!             queue.dictate_into(&NOTE, DictationStyle::default(), dictated);
//!         }
//!         Err(_) => {}
//!     }
//! }
//!
//! fn start(queue: &mut UiQueue<'_>) {
//!     queue.dictate_into(&NOTE, DictationStyle::default(), dictated);
//! }
//! ```
//!
//! One dictation runs at a time: starting another meanwhile logs a warning and drops its handler.
//! The firmware's dictation session takes about 3.6 KiB of app heap until the handler has run, and
//! dictating again from the handler briefly takes it twice.
use core::{
	ffi::{CStr, c_char, c_void},
	mem::ManuallyDrop,
	ptr::{self, NonNull},
};

use crate::{
	SyncCell, log, sys,
	types::{Callable, ErasedFn, Sig},
	ui::{UiGuard, UiQueue},
};

/// Why dictation produced no text. `Unavailable` means the phone app doesn't support dictation, none
/// is connected, or there isn't enough memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DictationError {
	TranscriptionRejected =
		sys::DictationSessionStatus_DictationSessionStatusFailureTranscriptionRejected,
	TranscriptionRejectedWithError =
		sys::DictationSessionStatus_DictationSessionStatusFailureTranscriptionRejectedWithError,
	SystemAborted         = sys::DictationSessionStatus_DictationSessionStatusFailureSystemAborted,
	NoSpeechDetected      =
		sys::DictationSessionStatus_DictationSessionStatusFailureNoSpeechDetected,
	ConnectivityError     =
		sys::DictationSessionStatus_DictationSessionStatusFailureConnectivityError,
	Disabled              = sys::DictationSessionStatus_DictationSessionStatusFailureDisabled,
	InternalError         = sys::DictationSessionStatus_DictationSessionStatusFailureInternalError,
	RecognizerError       =
		sys::DictationSessionStatus_DictationSessionStatusFailureRecognizerError,
	Unavailable,
}

impl DictationError {
	/// A short message for the user, in English.
	pub const fn message(self) -> &'static str {
		match self {
			Self::TranscriptionRejected => "Cancelled",
			Self::TranscriptionRejectedWithError => "Cancelled after an error",
			Self::SystemAborted => "Interrupted",
			Self::NoSpeechDetected => "No speech heard",
			Self::ConnectivityError => "Couldn't reach the phone",
			Self::Disabled => "Dictation is turned off",
			Self::InternalError => "Something went wrong",
			Self::RecognizerError => "Couldn't recognise that",
			Self::Unavailable => "Dictation isn't available",
		}
	}

	fn check(status: sys::DictationSessionStatus) -> Result<(), Self> {
		Err(match status {
			sys::DictationSessionStatus_DictationSessionStatusSuccess => return Ok(()),
			sys::DictationSessionStatus_DictationSessionStatusFailureTranscriptionRejected => {
				Self::TranscriptionRejected
			}
			sys::DictationSessionStatus_DictationSessionStatusFailureTranscriptionRejectedWithError => {
				Self::TranscriptionRejectedWithError
			}
			sys::DictationSessionStatus_DictationSessionStatusFailureSystemAborted => {
				Self::SystemAborted
			}
			sys::DictationSessionStatus_DictationSessionStatusFailureNoSpeechDetected => {
				Self::NoSpeechDetected
			}
			sys::DictationSessionStatus_DictationSessionStatusFailureConnectivityError => {
				Self::ConnectivityError
			}
			sys::DictationSessionStatus_DictationSessionStatusFailureDisabled => Self::Disabled,
			sys::DictationSessionStatus_DictationSessionStatusFailureRecognizerError => {
				Self::RecognizerError
			}
			_ => Self::InternalError,
		})
	}
}

/// Which of the firmware's screens dictation shows. Both default to on, as in the firmware.
#[derive(Clone, Copy)]
pub struct DictationStyle {
	/// Show the transcription for the user to accept or reject before the handler runs.
	pub confirm:       bool,
	/// Show errors on screen, rather than only handing them to the handler.
	pub error_dialogs: bool,
}

impl Default for DictationStyle {
	fn default() -> Self {
		Self {
			confirm:       true,
			error_dialogs: true,
		}
	}
}

/// A dictation handler's signature: the outcome, and the navigation queue.
enum OutcomeSig {}

impl Sig for OutcomeSig {
	type Args<'a: 'b, 'b> = (Result<&'b CStr, DictationError>, &'b mut UiQueue<'a>);
	type Output = ();
}

impl<F: FnMut(Result<&CStr, DictationError>, &mut UiQueue<'_>)> Callable<OutcomeSig> for F {
	fn call<'a: 'b, 'b>(&mut self, (outcome, queue): <OutcomeSig as Sig>::Args<'a, 'b>) {
		self(outcome, queue);
	}
}

/// A dictation, from being queued until its handler runs: one allocation, holding the handler.
pub(crate) struct Dictation(ErasedFn<'static, OutcomeSig, Header>);

struct Header {
	// Through a pointer so that only apps that dictate link it
	start: unsafe fn(Dictation),
	// The window dropping cancels it, or null
	owner: *const c_void,
	style: DictationStyle,
}

impl Dictation {
	pub(crate) fn new(
		style: DictationStyle,
		owner: *const c_void,
		handler: impl FnOnce(Result<&CStr, DictationError>, &mut UiQueue<'_>) + 'static,
	) -> Self {
		let mut handler = Some(handler);
		let handler = move |outcome: Result<&CStr, DictationError>, queue: &mut UiQueue<'_>| {
			if let Some(handler) = handler.take() {
				handler(outcome, queue);
			}
		};
		Self(ErasedFn::new(
			Header {
				start,
				owner,
				style,
			},
			handler,
		))
	}

	/// For [`run`](Self::run), which frees it.
	pub(crate) fn into_raw(self) -> *mut c_void {
		ManuallyDrop::new(self).0.as_raw()
	}

	/// Start it, pushing the dictation screen. The handler runs from a later event.
	///
	/// # Safety
	/// `raw` is from [`into_raw`](Self::into_raw), and not used again. No guard is held: the
	/// dictation screen covering a window fires its callbacks. Whatever the handler reaches stays
	/// valid until it runs, or until [`cancel`] with its owner.
	pub(crate) unsafe fn run(raw: *mut c_void) {
		// SAFETY: passed on
		unsafe {
			let this = Self(ManuallyDrop::into_inner(ErasedFn::from_raw(raw)));
			(this.0.header().start)(this);
		}
	}

	fn finish(mut self, outcome: Result<&CStr, DictationError>) {
		let mut ui = UiGuard::enter_internal();
		let mut queue = UiQueue::new(&mut ui);
		self.0.call((outcome, &mut queue));
		drop(self);
	}
}

struct Active {
	dictation: Dictation,
	stage:     Stage,
}

enum Stage {
	Starting,
	Running(NonNull<sys::DictationSession>),
	/// It couldn't start. The timer reports that from a later event, so that dictating again from
	/// the handler can't recurse
	Failed(DictationError, *mut sys::AppTimer),
}

/// The dictation in progress. Emptied to cancel it, so an outcome arriving afterwards goes nowhere.
static ACTIVE: SyncCell<Option<Active>> = SyncCell::new(None);

/// [`cancel_active`] once a dictation has started, so that only apps that dictate link it.
static CANCEL: SyncCell<Option<fn(*const c_void)>> = SyncCell::new(None);

/// # Safety
/// As for [`Dictation::run`].
unsafe fn start(dictation: Dictation) {
	if let Some(active) = ACTIVE.take() {
		ACTIVE.set(Some(active));
		log::gneiss_log!(Warn, "already dictating");
		return;
	}
	let style = dictation.0.header().style;
	CANCEL.set(Some(cancel_active));
	ACTIVE.set(Some(Active {
		dictation,
		stage: Stage::Starting,
	}));
	// SAFETY: no context; NULL without phone support
	let session = unsafe { sys::dictation_session_create(0, Some(result), ptr::null_mut()) };
	let started = NonNull::new(session)
		.ok_or(DictationError::Unavailable)
		.and_then(|live| {
			// SAFETY: just made, and not started
			let status = unsafe {
				sys::dictation_session_enable_confirmation(session, style.confirm);
				sys::dictation_session_enable_error_dialogs(session, style.error_dialogs);
				sys::dictation_session_start(session)
			};
			DictationError::check(status).map(|()| live)
		});
	match ACTIVE.take() {
		Some(Active {
			dictation,
			stage: Stage::Starting,
		}) => {
			let stage = match started {
				Ok(session) => Stage::Running(session),
				Err(error) => {
					// SAFETY: ours, and not in progress. Does nothing for NULL
					unsafe { sys::dictation_session_destroy(session) };
					// SAFETY: no data
					let timer =
						unsafe { sys::app_timer_register(0, Some(failed), ptr::null_mut()) };
					if timer.is_null() {
						log::gneiss_log!(Error, "no memory to report a failed dictation");
						return;
					}
					Stage::Failed(error, timer)
				}
			};
			ACTIVE.set(Some(Active { dictation, stage }));
		}
		// A window callback fired by the dictation screen cancelled it
		other => {
			ACTIVE.set(other);
			// SAFETY: ours. In progress, the firmware frees it once its result has been handed over
			unsafe { sys::dictation_session_destroy(session) };
		}
	}
}

unsafe extern "C" fn failed(_: *mut c_void) {
	// Cancelling cancels the timer, and nothing else starts until this has run
	if let Some(Active {
		dictation,
		stage: Stage::Failed(error, _),
	}) = ACTIVE.take()
	{
		dictation.finish(Err(error));
	}
}

/// Cancel the dictation `owner` started, if there is one, so its handler never runs. The dictation
/// screen stays until the user is done with it.
pub(crate) fn cancel(owner: *const c_void) {
	if let Some(cancel) = CANCEL.get() {
		cancel(owner);
	}
}

fn cancel_active(owner: *const c_void) {
	let Some(active) = ACTIVE.take() else {
		return;
	};
	if active.dictation.0.header().owner != owner {
		ACTIVE.set(Some(active));
		return;
	}
	match active.stage {
		// The firmware is still using the session: start destroys it
		Stage::Starting => {}
		// SAFETY: ours. In progress, the firmware frees it once its result has been handed over
		Stage::Running(session) => unsafe {
			sys::dictation_session_destroy(session.as_ptr());
		},
		// SAFETY: ours, and it hasn't fired, as that empties ACTIVE
		Stage::Failed(_, timer) => unsafe { sys::app_timer_cancel(timer) },
	}
}

unsafe extern "C" fn result(
	session: *mut sys::DictationSession,
	status: sys::DictationSessionStatus,
	text: *mut c_char,
	_: *mut c_void,
) {
	let Some(active) = ACTIVE.take() else {
		return;
	};
	if !matches!(active.stage, Stage::Running(ours) if ours.as_ptr() == session) {
		ACTIVE.set(Some(active));
		return;
	}
	// SAFETY: ours, and in its result callback, so the firmware frees it once this returns
	unsafe { sys::dictation_session_destroy(session) };
	let outcome = DictationError::check(status).map(|()| {
		if text.is_null() {
			c""
		} else {
			// SAFETY: on success the firmware hands a NUL-terminated transcription, valid for the call
			unsafe { CStr::from_ptr(text) }
		}
	});
	active.dictation.finish(outcome);
}
