//! Image resources: bitmaps and their palettes, and draw command images and sequences.
//!
//! A [`GBitMap`] is shown by a [`BitmapLayer`](crate::ui::BitmapLayer) or drawn with
//! [`GContext::draw_bitmap`](crate::ui::graphics::GContext::draw_bitmap). Draw command images and
//! sequences are vector graphics, drawn from a [`DataLayer`](crate::ui::DataLayer) with
//! [`draw_pdc`](crate::ui::graphics::GContext::draw_pdc) and
//! [`draw_pdc_sequence`](crate::ui::graphics::GContext::draw_pdc_sequence). Each type owns its
//! firmware object and frees it on drop.
use core::{cell::Cell, ops::Deref, ptr::NonNull, slice};

extern crate alloc;
use alloc::rc::Rc;

use crate::{
	SyncCell, log,
	resource::{
		ImageKey, PdcKey, PdcSeqKey,
		persist::{__persist_pod, __recover_pod, Persist, PersistKey, Recover},
	},
	status::StatusError,
	sys,
	ui::graphics::{Colour, Rectangle, Size, grect, size},
};

/// A palette several bitmaps can share, set with [`GBitMap::set_shared_palette`]. It holds 16
/// colours, enough for any palettised format; smaller formats use the first 2 or 4.
#[repr(transparent)]
pub struct SharedPalette {
	inner: [SyncCell<Colour>; 16],
}

impl SharedPalette {
	/// Construct Self from an array. Usable in const context
	/// ```no_run
	/// # use gneiss::{resource::image::SharedPalette, ui::graphics::Colour};
	/// static PALETTE: SharedPalette = SharedPalette::new([Colour { argb: 0xa5 }; 16]);
	/// ```
	pub const fn new(val: [Colour; 16]) -> Self {
		Self {
			inner: val.map(SyncCell::new),
		}
	}

	/// Construct self from an array and leak it onto the heap ([`PebbleAlloc`](crate::alloc::PebbleAlloc)),
	/// yielding the `&'static` that [`GBitMap::set_shared_palette`] requires.
	/// Convenience for runtime-created shared palettes
	pub fn new_leak(val: [Colour; 16]) -> &'static Self {
		use alloc::boxed::Box;
		Box::leak(Box::new_in(Self::new(val), crate::alloc::PebbleAlloc))
	}

	/// For static allocations, get a pointer to Self viewed as `sys::GColor`
	/// used at FFI boundary
	pub fn as_sys_ptr(&'static self) -> *mut sys::GColor {
		core::ptr::from_ref(self).cast_mut().cast()
	}

	/// Set a palette entry. NOP on OOB.
	pub fn set(&self, i: usize, val: Colour) {
		if let Some(v) = self.inner.get(i) {
			v.set(val);
		}
	}

	/// Get a palette entry. NOP on OOB
	pub fn get(&self, i: usize) -> Option<Colour> {
		self.inner.get(i).map(|c| c.get())
	}
}

/// Stored as its 16 colours, a byte each, in one key.
impl Persist for SharedPalette {
	fn persist(&self, key: PersistKey<Self>) -> Result<u32, StatusError> {
		__persist_pod(&self.inner.each_ref().map(|c| c.get().argb), key.key())
	}
}

impl SharedPalette {
	/// Set every colour from the palette stored at `key`, in place, such as for a `static` palette
	/// bitmaps already share. `false`, leaving the palette as it was, if `key` is unset. Bitmaps
	/// using it show the new colours when next drawn: mark their layers dirty.
	pub fn restore(&self, key: PersistKey<Self>) -> bool {
		let Some(argb) = __recover_pod::<[u8; 16]>(key.key()) else {
			return false;
		};
		for (cell, argb) in self.inner.iter().zip(argb) {
			cell.set(Colour { argb });
		}
		true
	}
}

impl Recover for SharedPalette {
	fn recover(key: PersistKey<Self>) -> Option<Self> {
		// Every byte is a colour
		__recover_pod::<[u8; 16]>(key.key()).map(|argb| Self::new(argb.map(|argb| Colour { argb })))
	}
}

/// A bitmap, loaded from an image resource.
pub struct GBitMap {
	inner: NonNull<sys::GBitmap>,
}

//	The following are currently absent from this type, and are either unimplemented!() or for a
//	future `GBitMapBuilder`-type API.
//	sys::gbitmap_get_data(bitmap);
//	sys::gbitmap_get_bytes_per_row(bitmap);
//	sys::gbitmap_get_data_row_info(bitmap, y);
//	sys::gbitmap_set_data(bitmap, data, format, row_size_bytes, free_on_destroy);
//	sys::gbitmap_set_bounds(bitmap, bounds);
impl GBitMap {
	/// Load the image resource `key`. `None` if the firmware is out of memory.
	pub fn load(key: ImageKey) -> Option<Self> {
		log::gneiss_log!(Debug, "Loading image resource {}", key.0.get());
		NonNull::new(unsafe { sys::gbitmap_create_with_resource(key.0.get()) })
			.map(|inner| GBitMap { inner })
	}

	/// A rectangle of this bitmap, sharing its pixels and palette. `rect` is in the coordinates of
	/// the bitmap everything was cut from, and is clipped to this one's [`bounds`](Self::bounds).
	/// The sub-bitmap keeps this one alive. `None` if the firmware is out of memory.
	pub fn sub(self: &Rc<Self>, rect: Rectangle) -> Option<SubBitMap> {
		SubBitMap::cut(self.inner.as_ptr(), rect, Rc::clone(self))
	}

	/// The palette of a 1, 2 or 4-bit palettised bitmap, to recolour it in place. `None` for other
	/// formats.
	///
	/// Every bitmap cut from the same root with [`sub`](Self::sub) shares it, as does every bitmap
	/// given the same [`SharedPalette`], so changing it recolours them all. They show the new
	/// colours when next drawn: mark their layers dirty.
	pub fn palette(&self) -> Option<&[Cell<Colour>]> {
		let len = match unsafe { sys::gbitmap_get_format(self.inner.as_ptr()) } {
			sys::GBitmapFormat_GBitmapFormat1BitPalette => 2,
			sys::GBitmapFormat_GBitmapFormat2BitPalette => 4,
			sys::GBitmapFormat_GBitmapFormat4BitPalette => 16,
			_ => return None,
		};
		// SAFETY: a palettised bitmap's palette holds at least `len` colours, and lives as long as
		// the bitmap or its root. Every view of it is shared and reaches it through cells
		Some(unsafe {
			slice::from_raw_parts(sys::gbitmap_get_palette(self.inner.as_ptr()).cast(), len)
		})
	}

	/// The top-left of [`bounds`](Self::bounds).
	pub fn origin(&self) -> sys::GPoint {
		self.bounds().origin
	}

	/// The size of [`bounds`](Self::bounds).
	pub fn size(&self) -> sys::GSize {
		self.bounds().size
	}

	/// The part of the bitmap that gets drawn, usually all of it.
	pub fn bounds(&self) -> sys::GRect {
		unsafe { sys::gbitmap_get_bounds(self.inner.as_ptr()) }
	}

	/// The raw bitmap, valid while this `GBitMap` lives.
	pub fn as_ptr(&self) -> *mut sys::GBitmap {
		self.inner.as_ptr()
	}

	/// Draw with `shared` instead of the bitmap's own palette, so several bitmaps can be recoloured
	/// together.
	pub fn set_shared_palette(&mut self, shared: &'static SharedPalette) {
		// SAFETY: &mut self means no palette() borrow is live and, for a root in an Rc, no
		// sub-bitmap points at the palette the firmware frees here
		unsafe {
			sys::gbitmap_set_palette(self.inner.as_ptr(), shared.as_sys_ptr(), false);
		}
	}
}

impl Drop for GBitMap {
	fn drop(&mut self) {
		unsafe { sys::gbitmap_destroy(self.inner.as_ptr()) }
	}
}

/// A rectangle of another bitmap, from [`GBitMap::sub`], sharing its pixels and palette. Use it
/// as a [`GBitMap`]: [`BitmapLayer`](crate::ui::BitmapLayer) and
/// [`draw_bitmap`](crate::ui::graphics::GContext::draw_bitmap) take it.
pub struct SubBitMap {
	bitmap: GBitMap,
	root:   Rc<GBitMap>,
}

impl SubBitMap {
	fn cut(base: *mut sys::GBitmap, rect: Rectangle, root: Rc<GBitMap>) -> Option<Self> {
		// SAFETY: base is live, as root keeps it so; the firmware copies it and owns neither its
		// pixels nor its palette, so destroying the copy frees only the copy. NULL on OOM
		let inner = unsafe { sys::gbitmap_create_as_sub_bitmap(base, grect(rect)) };
		Some(Self {
			bitmap: GBitMap {
				inner: NonNull::new(inner)?,
			},
			root,
		})
	}

	/// A rectangle of this sub-bitmap, as for [`GBitMap::sub`].
	pub fn sub(&self, rect: Rectangle) -> Option<SubBitMap> {
		Self::cut(self.bitmap.inner.as_ptr(), rect, Rc::clone(&self.root))
	}
}

impl Deref for SubBitMap {
	type Target = GBitMap;

	fn deref(&self) -> &GBitMap {
		&self.bitmap
	}
}

impl core::borrow::Borrow<GBitMap> for SubBitMap {
	fn borrow(&self) -> &GBitMap {
		&self.bitmap
	}
}

/// A draw command image: vector graphics, from an `svg` or `pdc` resource.
pub struct DrawCommand {
	inner: NonNull<sys::GDrawCommandImage>,
}
impl DrawCommand {
	/// Load the resource `key`. `None` if the firmware is out of memory.
	pub fn load(key: PdcKey) -> Option<Self> {
		log::gneiss_log!(Debug, "Loading draw command resource {}", key.0.get());
		NonNull::new(unsafe { sys::gdraw_command_image_create_with_resource(key.0.get()) })
			.map(|inner| DrawCommand { inner })
	}

	/// The size the image draws within, from the point it's drawn at.
	pub fn bounds(&self) -> Size {
		size(unsafe { sys::gdraw_command_image_get_bounds_size(self.inner.as_ptr()) })
	}

	/// The raw image, valid while this `DrawCommand` lives.
	pub fn as_ptr(&self) -> *mut sys::GDrawCommandImage {
		self.inner.as_ptr()
	}
}
impl Drop for DrawCommand {
	fn drop(&mut self) {
		unsafe { sys::gdraw_command_image_destroy(self.inner.as_ptr()) }
	}
}

/// A draw command sequence: frames of vector graphics, from a directory of `svg` files or an
/// animated `pdc`.
pub struct DrawCommandSequence {
	inner: NonNull<sys::GDrawCommandSequence>,
}
impl DrawCommandSequence {
	/// Load the resource `key`. `None` if the firmware is out of memory.
	pub fn load(key: PdcSeqKey) -> Option<Self> {
		log::gneiss_log!(
			Debug,
			"Loading draw command sequence resource {}",
			key.0.get()
		);
		NonNull::new(unsafe { sys::gdraw_command_sequence_create_with_resource(key.0.get()) })
			.map(|inner| DrawCommandSequence { inner })
	}

	/// The size every frame draws within, from the point it's drawn at.
	pub fn bounds(&self) -> Size {
		size(unsafe { sys::gdraw_command_sequence_get_bounds_size(self.inner.as_ptr()) })
	}

	/// The raw sequence, valid while this `DrawCommandSequence` lives.
	pub fn as_ptr(&self) -> *mut sys::GDrawCommandSequence {
		self.inner.as_ptr()
	}
}
impl Drop for DrawCommandSequence {
	fn drop(&mut self) {
		unsafe { sys::gdraw_command_sequence_destroy(self.inner.as_ptr()) }
	}
}
