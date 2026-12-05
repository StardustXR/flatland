//! Spatial input for a whole panel: one component on an entity whose field is the union of every
//! input region (see [`input_shape`]).
//!
//! Detection runs locally against the entity's shape, so it works for any field shape: the signed
//! distance says how far away an input is, and the gradient says which side it's on, so only
//! inputs coming at the front count. [`Layout`] is only used to turn a hit into a surface and px.
//!
//! Each input method gets at most one role at a time, claimed by whichever action happens first:
//! pressing a button makes it a [`Role::Pointer`], poking through the front makes it a
//! [`Role::Touch`]. Rays are always pointers. The role holds until that action ends.
//!
//! There's only one pointer, so among the methods that could drive it one owns it. Ownership is
//! sticky so the cursor doesn't flicker between hands: a method takes it when it arrives or
//! presses a button, keeps it while it hovers, and only when it leaves does the closest remaining
//! candidate take over.

// input methods hash by the identity of their server ref, which doesn't change under us
#![allow(clippy::mutable_key_type)]

use crate::layout::{Layout, local_to_px, px_to_local};
use glam::{Mat4, Vec2, Vec3, vec2};
use rustc_hash::{FxHashMap, FxHashSet};
use stardust_xr_asteroids::{
	CloneFnWrapper, Component, ComponentCreateInfo, Context, Inners, ValidState,
};
use stardust_xr_fusion::{
	Error,
	client::FrameInfo,
	drawable::{Line, LinePoint, Lines, LinesExt as _},
	fields::Shape,
	suis::{DatamapData, Finger, Hand, InputDataType, InputMethod},
	types::{Color, rgba_linear},
};
use stardust_xr_molecules::{
	DebugSettings,
	input_action::{InputQueue, InputSnapshot},
	lines::{self, LineExt as _},
};
use stardust_xr_panels::panel_item::SurfaceId;
use std::{
	collections::HashMap,
	f32::consts::FRAC_PI_2,
	hash::BuildHasher,
	sync::{
		Arc,
		atomic::{AtomicU32, Ordering},
	},
	time::{Duration, Instant},
};

/// meters from the front face, past this a finger isn't hovering anymore
pub const MAX_HOVER_DISTANCE: f32 = 0.05;
const MIN_RING_RADIUS: f32 = 0.002;
/// about the size of an average fingertip
const FINGERTIP_RADIUS: f32 = 0.008;
/// how far in front of the panel a pinch drives the pointer, in meters
const PINCH_POINTER_RANGE: std::ops::Range<f32> = 0.05..0.2;
/// thumb to fingertip, in meters, closer than this is a pinch
const PINCH_DISTANCE: f32 = 0.02;
/// gradient z above this counts as the front face
const FRONT_FACING: f32 = 0.5;
/// how long the pointer holds still after a press so the click lands where it was aimed
const CLICK_FREEZE: Duration = Duration::from_millis(300);
const RAY_MAX_STEPS: usize = 64;
const RAY_MAX_DISTANCE: f32 = 10.0;
const RAY_HIT_EPSILON: f32 = 0.0001;

/// touch ids are unique across every panel input, since touch move and up don't say which surface
static NEXT_TOUCH_ID: AtomicU32 = AtomicU32::new(1);

/// the union of every input region, as boxes in the screen's spatial frame
pub fn input_shape(layout: &Layout, density: f32) -> Shape {
	let size = layout.size();
	Shape::Union {
		shapes: layout
			.placed
			.iter()
			.flat_map(|s| s.input.iter().map(move |&(min, max)| (s, min, max)))
			.map(|(s, min, max)| {
				let center = px_to_local(size, density, (min + max) / 2.0);
				let extent = (max - min) / density;
				Shape::Transform {
					shape: Box::new(Shape::Box {
						size: extent.extend(s.thickness).into(),
					}),
					transform: Mat4::from_translation(center.extend(s.front - s.thickness / 2.0))
						.into(),
				}
			})
			.collect(),
	}
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerEvent {
	/// toplevel px, `claim` is set when this input just took the pointer
	Motion {
		pos: Vec2,
		claim: bool,
	},
	Button {
		button: u32,
		pressed: bool,
	},
	/// px
	Scroll(Vec2),
	ScrollStop,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TouchEvent {
	/// surface px
	Down {
		id: u32,
		surface: SurfaceId,
		pos: Vec2,
	},
	Move {
		id: u32,
		pos: Vec2,
	},
	Up {
		id: u32,
	},
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchHover {
	pub surface: SurfaceId,
	/// toplevel px
	pub pos: Vec2,
	/// meters from the front face
	pub distance: f32,
	pub touching: bool,
}
impl TouchHover {
	/// small and far away, growing to fingertip size as it gets close, accent colored once touching
	pub fn ring(&self, center: Vec3, accent: Color) -> Line {
		let t = 1.0 - (self.distance / MAX_HOVER_DISTANCE).min(1.0);
		let radius = MIN_RING_RADIUS + (FINGERTIP_RADIUS - MIN_RING_RADIUS) * t;
		let color = if self.touching {
			accent
		} else {
			rgba_linear!(1.0, 1.0, 1.0, 1.0)
		};
		// molecules circles lie on XZ, so stand them up to face the user
		let transform = Mat4::from_translation(center) * Mat4::from_rotation_x(FRAC_PI_2);
		lines::circle(24, 0.0, radius)
			.thickness(0.001)
			.color(color)
			.transform(transform)
	}
}

/// whatever hasher molecules built its map with
type Inputs<S> = HashMap<InputMethod, Arc<InputSnapshot>, S>;

type Callback<State, E> = CloneFnWrapper<dyn Fn(&mut State, E) + Send + Sync>;

#[derive_where::derive_where(Debug, Clone)]
pub struct PanelInput<State: ValidState> {
	/// maps hits to surfaces and px, the entity's shape should be [`input_shape`] of it
	pub layout: Arc<Layout>,
	/// px per meter
	pub density: f32,
	/// degrees, how far off straight out of the front a pinch or tip can be and still point,
	/// 0 is only directly in front, 90 is anywhere level with the panel or in front of it
	pub max_hover_angle: f32,
	pub debug: Option<DebugSettings>,
	on_pointer: Callback<State, PointerEvent>,
	on_touch: Callback<State, TouchEvent>,
	on_hover: Callback<State, Vec<TouchHover>>,
}
impl<State: ValidState> PanelInput<State> {
	pub fn new(layout: Arc<Layout>, density: f32) -> Self {
		PanelInput {
			layout,
			density,
			max_hover_angle: 0.0,
			debug: None,
			on_pointer: CloneFnWrapper(Arc::new(|_, _| {})),
			on_touch: CloneFnWrapper(Arc::new(|_, _| {})),
			on_hover: CloneFnWrapper(Arc::new(|_, _| {})),
		}
	}
	pub fn max_hover_angle(mut self, degrees: f32) -> Self {
		self.max_hover_angle = degrees;
		self
	}
	pub fn debug(mut self, debug: Option<DebugSettings>) -> Self {
		self.debug = debug;
		self
	}
	pub fn on_pointer(
		mut self,
		f: impl Fn(&mut State, PointerEvent) + Send + Sync + 'static,
	) -> Self {
		self.on_pointer = CloneFnWrapper(Arc::new(f));
		self
	}
	pub fn on_touch(mut self, f: impl Fn(&mut State, TouchEvent) + Send + Sync + 'static) -> Self {
		self.on_touch = CloneFnWrapper(Arc::new(f));
		self
	}
	pub fn on_hover(
		mut self,
		f: impl Fn(&mut State, Vec<TouchHover>) + Send + Sync + 'static,
	) -> Self {
		self.on_hover = CloneFnWrapper(Arc::new(f));
		self
	}
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Role {
	/// bitmask of the buttons it's holding, see [`BUTTONS`]
	Pointer {
		held: u8,
	},
	Touch {
		id: u32,
		surface: SurfaceId,
	},
}

const BUTTONS: [u32; 3] = [
	input_event_codes::BTN_LEFT!(),
	input_event_codes::BTN_MIDDLE!(),
	input_event_codes::BTN_RIGHT!(),
];

/// where an input aims at the panel, in the screen's spatial frame
#[derive(Debug, Clone, Copy)]
struct Hit {
	point: Vec3,
	/// signed meters from the field, negative inside
	distance: f32,
	/// toplevel px
	px: Vec2,
}

pub struct PanelInputInner {
	queue: InputQueue,
	shape: Shape,
	lines: Lines,
	roles: FxHashMap<InputMethod, Role>,
	owner: Option<InputMethod>,
	/// pointer candidates last frame, so new arrivals can claim the pointer
	candidates: FxHashSet<InputMethod>,
	/// tips hovering in front last frame
	in_front: FxHashSet<InputMethod>,
	frozen_until: Instant,
	scrolling: bool,
	hovers: Vec<TouchHover>,
}

impl<State: ValidState> Component<State> for PanelInput<State> {
	type Inner = PanelInputInner;
	type Error = Error;

	async fn create_inner(
		&self,
		context: &Context,
		info: ComponentCreateInfo<'_>,
	) -> Result<Self::Inner, Self::Error> {
		let queue = InputQueue::new(
			&context.stardust_client,
			info.spatial.clone(),
			info.field.clone(),
			info.spatial.clone().spatial_ref().await?,
		)
		.await?;
		let lines = Lines::new(&context.stardust_client, info.spatial, Vec::new()).await?;
		Ok(PanelInputInner {
			queue,
			shape: info.shape.clone(),
			lines,
			roles: FxHashMap::default(),
			owner: None,
			candidates: FxHashSet::default(),
			in_front: FxHashSet::default(),
			frozen_until: Instant::now(),
			scrolling: false,
			hovers: Vec::new(),
		})
	}

	fn diff(
		&self,
		_old: &Self,
		_context: &Context,
		info: ComponentCreateInfo<'_>,
		inners: &mut Inners<'_, State, Self>,
	) {
		let inner = inners.self_inner();
		if &inner.shape != info.shape {
			inner.shape = info.shape.clone();
		}
	}

	fn frame(
		&self,
		_context: &Context,
		info: &FrameInfo,
		state: &mut State,
		inners: &mut Inners<'_, State, Self>,
	) {
		let inner = inners.self_inner();
		if !inner.queue.handle_events() {
			return;
		}
		inner.update(self, state, info);
	}
}

impl PanelInputInner {
	fn update<State: ValidState>(
		&mut self,
		decl: &PanelInput<State>,
		state: &mut State,
		info: &FrameInfo,
	) {
		let inputs = self.queue.input();

		// inputs that left end whatever they were doing
		let gone = self
			.roles
			.keys()
			.filter(|m| !inputs.contains_key(*m))
			.cloned()
			.collect::<Vec<_>>();
		for method in gone {
			match self.roles.remove(&method) {
				Some(Role::Touch { id, .. }) => (decl.on_touch.0)(state, TouchEvent::Up { id }),
				Some(Role::Pointer { held }) => release_buttons(decl, state, held),
				None => (),
			}
		}
		if self.owner.as_ref().is_some_and(|o| !inputs.contains_key(o)) {
			self.owner = None;
		}

		// touch first, so a finger poking through claims its hand before a pinch can
		self.update_touch(decl, state, &inputs);
		self.update_pointer(decl, state, info, &inputs);
		self.update_signifiers(decl, &inputs);
	}

	fn update_touch<State: ValidState>(
		&mut self,
		decl: &PanelInput<State>,
		state: &mut State,
		inputs: &Inputs<impl BuildHasher>,
	) {
		let touch = |state: &mut State, e| (decl.on_touch.0)(state, e);
		let mut hovers = Vec::new();
		let mut in_front = FxHashSet::default();
		for (method, input) in inputs {
			let Some(tip) = touch_point(input) else {
				continue;
			};
			match self.roles.get(method).copied() {
				Some(Role::Pointer { .. }) => continue,
				// a touch holds while the tip stays behind its surface's front, however deep
				Some(Role::Touch { id, surface }) => {
					let px = local_to_px(decl.layout.size(), decl.density, tip.truncate());
					let inside = decl.layout.get(surface).filter(|s| {
						tip.z < s.front && px.cmpge(s.min).all() && px.cmple(s.max).all()
					});
					if let Some(s) = inside {
						hovers.push(TouchHover {
							surface,
							pos: px,
							distance: 0.0,
							touching: true,
						});
						touch(
							state,
							TouchEvent::Move {
								id,
								pos: px - s.min,
							},
						);
					} else {
						self.roles.remove(method);
						self.queue.release_capture(input);
						touch(state, TouchEvent::Up { id });
					}
				}
				// only from the front, a finger coming through the back or sides does nothing
				None => {
					let sample = self.shape.sample(tip);
					// a fast tap can land past the middle of a thin box in one frame, where the
					// closest face is the back, so having been in front last frame is enough
					let from_front = sample.gradient.z >= FRONT_FACING
						|| (sample.distance <= 0.0 && self.in_front.contains(method));
					if !from_front || sample.distance > MAX_HOVER_DISTANCE {
						continue;
					}
					in_front.insert(method.clone());
					let px = local_to_px(
						decl.layout.size(),
						decl.density,
						Vec3::from(sample.closest_point).truncate(),
					);
					let Some(surface) = decl.layout.target(px) else {
						continue;
					};
					let touching = sample.distance <= 0.0;
					hovers.push(TouchHover {
						surface,
						pos: px,
						distance: sample.distance.max(0.0),
						touching,
					});
					if !touching {
						continue;
					}
					let id = NEXT_TOUCH_ID.fetch_add(1, Ordering::Relaxed);
					self.roles
						.insert(method.clone(), Role::Touch { id, surface });
					self.queue.start_capture(input);
					if self.owner.as_ref() == Some(method) {
						self.owner = None;
					}
					let origin = decl.layout.get(surface).map_or(Vec2::ZERO, |s| s.min);
					touch(
						state,
						TouchEvent::Down {
							id,
							surface,
							pos: px - origin,
						},
					);
				}
			}
		}
		self.in_front = in_front;
		if hovers != self.hovers {
			self.hovers = hovers.clone();
			(decl.on_hover.0)(state, hovers);
		}
	}

	fn update_pointer<State: ValidState>(
		&mut self,
		decl: &PanelInput<State>,
		state: &mut State,
		info: &FrameInfo,
		inputs: &Inputs<impl BuildHasher>,
	) {
		let pointer = |state: &mut State, e| (decl.on_pointer.0)(state, e);
		// everything not touching can drive the pointer
		let candidates = inputs
			.iter()
			.filter(|(m, _)| !matches!(self.roles.get(*m), Some(Role::Touch { .. })))
			.filter_map(|(m, input)| {
				Some((m.clone(), input.clone(), self.pointer_hit(decl, input)?))
			})
			.collect::<Vec<_>>();
		let arrived = |m: &InputMethod| !self.candidates.contains(m);
		let owner_held = self.owner.as_ref().is_some_and(
			|o| matches!(self.roles.get(o), Some(Role::Pointer { held }) if *held != 0),
		);
		// an owner that wandered off without holding anything lets go
		if !owner_held
			&& let Some(owner) = &self.owner
			&& !candidates.iter().any(|(m, _, _)| m == owner)
		{
			self.owner = None;
		}
		// a held drag never gets interrupted, otherwise a press claims, then an arrival, and only
		// with no owner left does the closest take over
		let new_owner = (!owner_held)
			.then(|| {
				let others = || {
					candidates
						.iter()
						.filter(|(m, _, _)| self.owner.as_ref() != Some(m))
				};
				let closest =
					|a: &&(_, _, Hit), b: &&(_, _, Hit)| a.2.distance.total_cmp(&b.2.distance);
				others()
					.find(|(_, input, _)| pressed_buttons(input) != 0)
					.or_else(|| others().filter(|(m, _, _)| arrived(m)).min_by(closest))
					.or_else(|| {
						self.owner
							.is_none()
							.then(|| others().min_by(closest))
							.flatten()
					})
					.map(|(m, _, _)| m.clone())
			})
			.flatten();
		self.candidates = candidates.iter().map(|(m, _, _)| m.clone()).collect();
		let claim = new_owner.is_some();
		if new_owner.is_some() {
			self.owner = new_owner;
		}
		let Some(owner) = self.owner.clone() else {
			return;
		};
		let Some(input) = inputs.get(&owner) else {
			return;
		};
		let held = match self.roles.get(&owner) {
			Some(Role::Pointer { held }) => *held,
			_ => 0,
		};
		let hit = if held != 0 {
			self.drag_hit(decl, input)
		} else {
			candidates
				.iter()
				.find(|(m, _, _)| *m == owner)
				.map(|(_, _, hit)| *hit)
		};

		// motion before buttons, so a click lands where it was aimed
		if let Some(hit) = hit
			&& (claim || Instant::now() >= self.frozen_until)
		{
			pointer(state, PointerEvent::Motion { pos: hit.px, claim });
		}

		let now = pressed_buttons(input);
		for (i, &button) in BUTTONS.iter().enumerate() {
			let bit = 1 << i;
			if now & bit != held & bit {
				let pressed = now & bit != 0;
				if pressed {
					self.frozen_until = Instant::now() + CLICK_FREEZE;
				}
				pointer(state, PointerEvent::Button { button, pressed });
			}
		}
		// the first press locks the role, so it can't start touching mid click
		match (held, now) {
			(0, 0) => (),
			(_, 0) => {
				self.roles.remove(&owner);
				self.queue.release_capture(input);
			}
			(held, now) => {
				if held == 0 {
					self.queue.start_capture(input);
				}
				self.roles
					.insert(owner.clone(), Role::Pointer { held: now });
			}
		}

		let scroll = scroll(input, info.delta);
		if scroll != Vec2::ZERO {
			self.scrolling = true;
			pointer(state, PointerEvent::Scroll(scroll));
		} else if self.scrolling {
			self.scrolling = false;
			pointer(state, PointerEvent::ScrollStop);
		}
	}

	/// where an input would put the pointer, if it's aimed at the front of the panel
	fn pointer_hit<State: ValidState>(
		&self,
		decl: &PanelInput<State>,
		input: &InputSnapshot,
	) -> Option<Hit> {
		match input.input() {
			InputDataType::Pointer { data } => {
				let origin = Vec3::from(data.pose.position);
				let dir = Vec3::from(data.direction()).normalize();
				let (point, gradient, distance) = self.ray_march(origin, dir)?;
				// rays from behind or skimming the sides don't count
				(gradient.z >= FRONT_FACING && dir.z < 0.0).then_some(())?;
				self.hit(decl, point, distance)
			}
			InputDataType::Hand { data } => {
				let pinch = Vec3::from(data.stable_pinch_position());
				self.near_hit(decl, pinch)
			}
			InputDataType::Tip { data } => self.near_hit(decl, data.pose.position.into()),
		}
	}
	/// onto the panel's plane, unclamped, so a drag follows the hand past the edges
	fn drag_hit<State: ValidState>(
		&self,
		decl: &PanelInput<State>,
		input: &InputSnapshot,
	) -> Option<Hit> {
		let z = decl.layout.placed[0].front;
		let (point, distance) = match input.input() {
			InputDataType::Pointer { data } => {
				let origin = Vec3::from(data.pose.position);
				let dir = Vec3::from(data.direction()).normalize();
				let t = (z - origin.z) / dir.z;
				(0.0..RAY_MAX_DISTANCE).contains(&t).then_some(())?;
				(origin + dir * t, t)
			}
			InputDataType::Hand { data } => {
				let p = Vec3::from(data.stable_pinch_position());
				(p.with_z(z), p.z - z)
			}
			InputDataType::Tip { data } => {
				let p = Vec3::from(data.pose.position);
				(p.with_z(z), p.z - z)
			}
		};
		Some(Hit {
			point,
			distance,
			px: local_to_px(decl.layout.size(), decl.density, point.truncate()),
		})
	}
	/// a point hovering in front, close enough to point but too far to be touching
	fn near_hit<State: ValidState>(&self, decl: &PanelInput<State>, point: Vec3) -> Option<Hit> {
		let sample = self.shape.sample(point);
		// slack so 0 degrees survives float error from the transform
		(Vec3::from(sample.gradient).z >= decl.max_hover_angle.to_radians().cos() - 1e-4
			&& PINCH_POINTER_RANGE.contains(&sample.distance))
		.then_some(())?;
		self.hit(decl, sample.closest_point.into(), sample.distance)
	}
	fn hit<State: ValidState>(
		&self,
		decl: &PanelInput<State>,
		point: Vec3,
		distance: f32,
	) -> Option<Hit> {
		let px = local_to_px(decl.layout.size(), decl.density, point.truncate());
		decl.layout.target(px)?;
		Some(Hit {
			point,
			distance,
			px,
		})
	}
	/// sphere traced against the field, so the first hit is whatever's on top
	fn ray_march(&self, origin: Vec3, dir: Vec3) -> Option<(Vec3, Vec3, f32)> {
		let mut t = 0.0;
		for _ in 0..RAY_MAX_STEPS {
			let p = origin + dir * t;
			let sample = self.shape.sample(p);
			if sample.distance < RAY_HIT_EPSILON {
				return Some((p, sample.gradient.into(), t));
			}
			t += sample.distance;
			if t > RAY_MAX_DISTANCE {
				return None;
			}
		}
		None
	}

	fn update_signifiers<State: ValidState>(
		&mut self,
		decl: &PanelInput<State>,
		inputs: &Inputs<impl BuildHasher>,
	) {
		let mut lines = Vec::new();
		// a line from a pinch or tip to where it's pointing, rays already draw their own
		if let Some(owner) = &self.owner
			&& let Some(input) = inputs.get(owner)
			&& !matches!(input.input(), InputDataType::Pointer { .. })
		{
			let from: Vec3 = match input.input() {
				InputDataType::Hand { data } => data.predicted_pinch_position().into(),
				InputDataType::Tip { data } => data.pose.position.into(),
				InputDataType::Pointer { .. } => unreachable!(),
			};
			let interacting = matches!(self.roles.get(owner), Some(Role::Pointer { .. }));
			// held, the cursor runs off past the edge but the line stays anchored to the panel
			let on = if interacting {
				Some(self.shape.sample(from).closest_point.into())
			} else {
				self.pointer_hit(decl, input).map(|hit| hit.point)
			};
			if let Some(on) = on {
				lines.push(hover_line(on, from, interacting));
			}
		}
		if let Some(settings) = &decl.debug {
			lines.extend(self.debug_lines(decl, settings));
		}
		let _ = self.lines.set_lines(lines);
	}
	/// outlines every input region, front and back
	fn debug_lines<State: ValidState>(
		&self,
		decl: &PanelInput<State>,
		settings: &DebugSettings,
	) -> Vec<Line> {
		let size = decl.layout.size();
		let back_color = rgba_linear!(
			settings.line_color.c.r,
			settings.line_color.c.g,
			settings.line_color.c.b,
			settings.line_color.a * 0.5
		);
		decl.layout
			.placed
			.iter()
			.flat_map(|s| s.input.iter().map(move |&(min, max)| (s, min, max)))
			.flat_map(|(s, min, max)| {
				let center = px_to_local(size, decl.density, (min + max) / 2.0);
				let extent = (max - min) / decl.density;
				let front =
					lines::rounded_rectangle(extent.x, extent.y, settings.line_thickness * 0.5, 4)
						.thickness(settings.line_thickness)
						.color(settings.line_color);
				let back = front.clone().color(back_color);
				[
					front.transform(Mat4::from_translation(center.extend(s.front))),
					back.transform(Mat4::from_translation(center.extend(s.front - s.thickness))),
				]
			})
			.collect()
	}
}

fn release_buttons<State: ValidState>(decl: &PanelInput<State>, state: &mut State, held: u8) {
	for (i, &button) in BUTTONS.iter().enumerate() {
		if held & (1 << i) != 0 {
			(decl.on_pointer.0)(
				state,
				PointerEvent::Button {
					button,
					pressed: false,
				},
			);
		}
	}
}

/// fingertip or tool tip, whatever pokes
fn touch_point(input: &InputSnapshot) -> Option<Vec3> {
	match input.input() {
		InputDataType::Hand { data } => Some(data.index.tip.pose.position.into()),
		InputDataType::Tip { data } => Some(data.pose.position.into()),
		InputDataType::Pointer { .. } => None,
	}
}

/// bitmask of [`BUTTONS`] this input is pressing
fn pressed_buttons(input: &InputSnapshot) -> u8 {
	let pinch = |h: &Hand, finger: fn(&Hand) -> &Finger| {
		Vec3::from(h.thumb.tip.pose.position).distance(finger(h).tip.pose.position.into())
			< PINCH_DISTANCE
	};
	let pressed: [bool; 3] = match input.input() {
		InputDataType::Hand { data: h } => [
			pinch(h, |h| &h.index),
			pinch(h, |h| &h.middle),
			pinch(h, |h| &h.ring),
		],
		_ => [
			input.datamap_f32("select") > 0.5,
			input.datamap_f32("middle") > 0.5,
			input.datamap_f32("context") > 0.5,
		],
	};
	pressed
		.iter()
		.enumerate()
		.fold(0, |mask, (i, &p)| mask | ((p as u8) << i))
}

/// px this frame, from whatever scroll the input reports
fn scroll(input: &InputSnapshot, delta: f32) -> Vec2 {
	let get = |key| match input.semantic.datamap.get(key) {
		Some(DatamapData::Vec2 { value }) => vec2(value.x, value.y),
		_ => Vec2::ZERO,
	};
	// TODO: fix the server, it doesn't send the events some apps need to register continuous
	// scroll, so "scroll" is treated as a rate
	get("scroll_continuous") + get("scroll_discrete") + get("scroll") * delta
}

fn hover_line(on: Vec3, from: Vec3, interacting: bool) -> Line {
	let settings = stardust_xr_molecules::hover_plane::HoverPlaneSettings::default();
	let (start, end) = if interacting {
		(
			settings.line_start_color_interact,
			settings.line_end_color_interact,
		)
	} else {
		(
			settings.line_start_color_hover,
			settings.line_end_color_hover,
		)
	};
	Line {
		points: vec![
			LinePoint {
				point: on.into(),
				thickness: settings.line_start_thickness,
				color: start,
			},
			LinePoint {
				point: from.into(),
				thickness: settings.line_end_thickness,
				color: end,
			},
		],
		cyclic: false,
	}
}
