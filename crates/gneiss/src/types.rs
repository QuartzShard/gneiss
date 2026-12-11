//! Typed versions of the data the firmware hands to service handlers, and misc Type-level tools.
pub mod accel;
pub mod angle;
pub mod battery;
pub mod compass;
pub mod connection;
pub mod dict;
pub mod focus;
pub mod health;
pub mod status;
pub mod system;
pub mod time;
pub mod touch;
#[cfg(not(pbl_platform_aplite))]
pub mod unobstructed;
pub mod wakeup;

extern crate alloc;
use alloc::boxed::Box;
use core::{
	cell::Cell,
	ffi,
	marker::{PhantomData, Tuple},
	mem,
	ops::Deref,
	ptr::NonNull,
};

use crate::alloc::PebbleAlloc;

/// A [`Cell`] that can be held in a `static`, for state shared between callbacks. It derefs to the
/// `Cell`, so it has all of `Cell`'s methods.
///
/// ```no_run
/// # use gneiss::SyncCell;
/// static PRESSES: SyncCell<u32> = SyncCell::new(0);
///
/// fn on_press() {
///     PRESSES.set(PRESSES.get() + 1);
/// }
/// ```
///
/// It is [`Sync`] because PebbleOS runs all of an app's code on a single task, so a shared
/// reference never reaches another thread. It is not an atomic: read-modify-write atomics never
/// complete on the Pebble Time 2.
#[repr(transparent)]
pub struct SyncCell<T: ?Sized>(Cell<T>);

// SAFETY: PebbleOS runs all app code on a single task.
unsafe impl<T: ?Sized> Sync for SyncCell<T> {}

impl<T> SyncCell<T> {
	pub const fn new(value: T) -> Self {
		Self(Cell::new(value))
	}
}

impl<T: ?Sized> Deref for SyncCell<T> {
	type Target = Cell<T>;

	fn deref(&self) -> &Cell<T> {
		&self.0
	}
}

impl<T: Default> Default for SyncCell<T> {
	fn default() -> Self {
		Self::new(T::default())
	}
}

/// Crate internal `Box<dyn FnMut>` in one word, with a `Header` from the closure's owner.
///
/// - With nothing to store, neither captures nor a header, the word is the closure's call shim.
/// - Otherwise it points to one allocation: [`Head`], then the closure.
///
/// Bit 0 tells them apart: set in every Thumb function pointer, clear in every allocation's. The shims
/// are written at runtime, so unlike a vtable they need no load-time relocation.
///
/// With a header, the word can be a firmware callback's data: [`as_raw`](Self::as_raw) and
/// [`from_raw`](Self::from_raw).
#[repr(transparent)]
pub(crate) struct ErasedFn<'f, S: Sig, Header = ()> {
	ptr: ErasedPtr,
	_f:  PhantomData<(&'f (), fn(S), Header)>,
}

const _: () = assert!(
	cfg!(target_arch = "arm"),
	"ErasedFn needs Thumb function pointers"
);

#[derive(Clone, Copy)]
#[repr(transparent)]
struct ErasedPtr(NonNull<()>);

// rust-call spreads the argument tuple over registers instead of passing a pointer to it
type CallShim<S> = for<'a, 'b> unsafe extern "rust-call" fn(
	ErasedPtr,
	<S as Sig>::Args<'a, 'b>,
) -> <S as Sig>::Output;

/// The start of every [`ErasedFn`] allocation, readable without knowing the closure's type.
#[repr(C)]
struct Head<S: Sig, Header> {
	call:   CallShim<S>,
	drop:   unsafe fn(ErasedPtr),
	header: Header,
}

/// An [`ErasedFn`]'s allocation. `fun` is only reached where `F` is known: its offset depends on
/// `F`'s alignment.
#[repr(C)]
struct Allocation<S: Sig, Header, F> {
	head: Head<S, Header>,
	fun:  F,
}

/// The signature of an [`ErasedFn`]. `'b` is a short borrow of a context living for `'a`, such as
/// `&'b mut UiQueue<'a>`
pub(crate) trait Sig {
	type Args<'a: 'b, 'b>: Tuple;
	type Output;
}

/// Calling an `F` with a [`Sig`]'s arguments. One blanket impl per signature, over the matching
/// `FnMut`.
pub(crate) trait Callable<S: Sig> {
	fn call<'a: 'b, 'b>(&mut self, args: S::Args<'a, 'b>) -> S::Output;
}

impl<'f, S: Sig, Header> ErasedFn<'f, S, Header> {
	pub(crate) fn new<F: Callable<S> + 'f>(header: Header, fun: F) -> Self {
		let ptr = if const { size_of::<(Header, F)>() == 0 && !mem::needs_drop::<(Header, F)>() } {
			mem::forget((header, fun));
			let call: CallShim<S> = ErasedPtr::call_inline::<S, F>;
			call as *mut ()
		} else {
			let allocation = Allocation {
				head: Head::<S, Header> {
					call: ErasedPtr::call_allocated::<S, Header, F>,
					drop: ErasedPtr::free::<S, Header, F>,
					header,
				},
				fun,
			};
			Box::into_raw_with_allocator(Box::new_in(allocation, PebbleAlloc))
				.0
				.cast()
		};
		Self {
			// SAFETY: a function's or a Box's, so not null
			ptr: ErasedPtr(unsafe { NonNull::new_unchecked(ptr) }),
			_f:  PhantomData,
		}
	}

	/// The allocation's head. `None` if the word is the call shim.
	fn head(&self) -> Option<*mut Head<S, Header>> {
		let ptr = self.ptr.0.as_ptr();
		(ptr.addr() & 1 == 0).then_some(ptr.cast())
	}

	pub(crate) fn call<'a: 'b, 'b>(&mut self, args: S::Args<'a, 'b>) -> S::Output {
		// SAFETY: the word is one or the other, as new made it. &mut self keeps any allocation live
		// and excludes any other borrow of the closure
		unsafe {
			let call = match self.head() {
				Some(head) => (*head).call,
				None => mem::transmute::<ErasedPtr, CallShim<S>>(self.ptr),
			};
			call(self.ptr, args)
		}
	}

	/// The header. [`call`](Self::call) only borrows the closure, so through another handle from
	/// [`from_raw`](Self::from_raw) this stays readable while that runs.
	pub(crate) fn header(&self) -> &Header {
		const { assert!(size_of::<Header>() != 0) };
		// SAFETY: a header always allocates, &self keeps that live, and nothing borrows the header
		// mutably
		unsafe { &(*self.ptr.0.as_ptr().cast::<Head<S, Header>>()).header }
	}

	/// The word, for [`from_raw`](Self::from_raw).
	pub(crate) fn as_raw(&self) -> *mut ffi::c_void {
		self.ptr.0.as_ptr().cast()
	}

	/// The closure back from [`as_raw`](Self::as_raw). It isn't dropped with this.
	///
	/// # Safety
	/// `raw` must be from an `ErasedFn` of this type, not dropped while this is used, and only one
	/// handle may call the closure at a time.
	pub(crate) unsafe fn from_raw(raw: *mut ffi::c_void) -> mem::ManuallyDrop<Self> {
		mem::ManuallyDrop::new(Self {
			// SAFETY: as_raw only ever gives a non-null pointer
			ptr: ErasedPtr(unsafe { NonNull::new_unchecked(raw.cast()) }),
			_f:  PhantomData,
		})
	}
}

impl<S: Sig, Header> Drop for ErasedFn<'_, S, Header> {
	fn drop(&mut self) {
		if let Some(head) = self.head() {
			// SAFETY: the allocation is live, its drop was paired with it in new, and this is the
			// only drop
			unsafe { ((*head).drop)(self.ptr) };
		}
	}
}

/// The shims, as methods so they can use the `rust-call` ABI, which takes only `self` and a tuple.
impl ErasedPtr {
	/// # Safety
	/// `F` must be zero-sized, with nothing to drop, and a value of it must have been forgotten.
	#[expect(clippy::unused_self, reason = "CallShim's signature")]
	unsafe extern "rust-call" fn call_inline<S: Sig, F: Callable<S>>(
		self,
		args: S::Args<'_, '_>,
	) -> S::Output {
		// SAFETY: a zero-sized F lives at any aligned address
		unsafe { NonNull::<F>::dangling().as_mut() }.call(args)
	}

	/// # Safety
	/// `self` must point to a live `Allocation<S, Header, F>`, with its closure not borrowed.
	unsafe extern "rust-call" fn call_allocated<S: Sig, Header, F: Callable<S>>(
		self,
		args: S::Args<'_, '_>,
	) -> S::Output {
		// SAFETY: passed on. Borrows the closure alone, so the header stays readable
		let fun = unsafe { &mut (*self.0.cast::<Allocation<S, Header, F>>().as_ptr()).fun };
		fun.call(args)
	}

	/// # Safety
	/// `self` must point to a live `Allocation<S, Header, F>` with no borrow into it, and never be
	/// used again.
	unsafe fn free<S: Sig, Header, F>(self) {
		// SAFETY: passed on
		drop(unsafe {
			Box::from_raw_in(
				self.0.cast::<Allocation<S, Header, F>>().as_ptr(),
				PebbleAlloc,
			)
		});
	}
}
