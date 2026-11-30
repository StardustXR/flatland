use glam::{Mat4, Quat, Vec2, Vec3, vec2, vec3};
use gluon_ipc::Node;
use initial_panel_placement::InitialPanelPlacement;
use layout::{Placed, SurfaceTree, geometry_vecs, size_vec};
use panel_input::{PanelInput, PointerEvent, TouchEvent, TouchHover, input_shape};
use pointer_2d::{Pointer2D, Pointer2DDepth, PointerOwner};
use resize_handles::ResizeHandles;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use stardust_xr_asteroids::{
	CloneFnWrapper, Context, Curve, CustomElement, Element, Entity, Migrate, Reify, Tasker,
	Transformable as _,
	client::{ClientState, run},
	components::{
		Derezzable, KeyboardHandler, MouseHandler, ScrollSource as AsteroidsScrollSource,
	},
	curve,
	elements::{Handle, Lines, Model, Spatial, Text},
	spring,
};
use stardust_xr_fusion::{
	drawable::{TextBounds, TextFit, XAlign, YAlign},
	fields::Shape,
	project_local_resources,
	types::{Posef, Resource, Size2, Vec2F, rgba_linear},
};
use stardust_xr_molecules::DebugSettings;
use stardust_xr_molecules::lines::{LineExt as _, circle, line_from_points};
use stardust_xr_panels::panel_item::{Geometry, ModifierState, ScrollSource, SurfaceUpdateTarget};
use stardust_xr_panels_asteroids::{
	panel_item_acceptor::PanelItemAcceptor,
	panel_shell::{PanelShell, PanelShellHandler},
	surface_model::SurfaceModel,
};
use std::{f32::consts::FRAC_PI_2, sync::Arc};
use tokio::sync::watch;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt as _};

pub mod close_button;
pub mod grab_ball;
pub mod initial_panel_placement;
pub mod layout;
pub mod panel_input;
pub mod pointer_2d;
// pub mod panel_shell_transfer;
pub mod resize_handles;

const TOPLEVEL_THICKNESS: f32 = 0.01;
const CHILD_THICKNESS: f32 = 0.005;
const INPUTLESS_CHILD_THICKNESS: f32 = 0.005;
const CURSOR_THICKNESS: f32 = 0.001;
/// how far past the surfaces' hull the cursor can go, in meters
const CURSOR_HULL_MARGIN: f32 = 0.002;
/// how far from a surface the cursor starts rising onto it, in meters
const CURSOR_DEPTH_MARGIN: f32 = 0.004;
/// period of the spring the cursor glides to a new depth on, in seconds
const CURSOR_DEPTH_SPRING: f32 = 0.1;
/// radius of the ball on a `Handle`
const HANDLE_RADIUS: f32 = 0.01;
const HANDLE_HEAD_OFFSET: [f32; 3] = [0.0, -0.02, 0.0];

// #[tokio::main(flavor = "current_thread")]
#[tokio::main]
async fn main() {
	let registry = tracing_subscriber::registry();
	#[cfg(feature = "tracy")]
	let registry = registry.with(tracing_tracy::TracyLayer::default());
	tracing::subscriber::set_global_default(
		registry
			.with(EnvFilter::from_default_env())
			.with(tracing_subscriber::fmt::layer().compact()),
	)
	.unwrap();

	run::<Flatland>(&[&project_local_resources!("data")])
		.await
		.unwrap()
}

type Shell = Node<PanelShellHandler>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Layer {
	/// the app's pixels, with the touch and pointer planes unless they're split off
	Screen { planes: bool },
	/// only the touch and pointer planes, outlined since there's nothing else to see
	SplitInput,
}

pub fn panel_resource() -> Resource {
	Resource::Namespaced {
		namespace: Flatland::APP_ID.into(),
		path: "panel".into(),
	}
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InputSurface {
	pub pose: Posef,
}

/// a quick ease out so a merge reads as snapping into the screen
fn merge_curve() -> Curve {
	curve(|t: f32| (t < 0.1).then(|| 1.0 - (1.0 - t / 0.1).powi(2)))
}

fn mix_pose(from: &Posef, to: &Posef, t: f32) -> Posef {
	Posef {
		position: Vec3::from(from.position).lerp(to.position.into(), t).into(),
		orientation: Quat::from(from.orientation)
			.slerp(to.orientation.into(), t)
			.into(),
	}
}

#[derive(Debug)]
pub struct Panel {
	shell: Shell,
	item: stardust_xr_panels::panel_item::PanelItem,
	release_pos_offset: Vec3,

	title: Option<String>,
	app_id: Option<String>,
	min_size: Option<Size2>,
	max_size: Option<Size2>,

	/// shared with the async mouse path so input reaches the app without waiting on a frame
	pointer: watch::Sender<Pointer2D>,
	cursor: Option<Geometry>,
	cursor_depth: Pointer2DDepth,

	tree: SurfaceTree,
}
impl Panel {
	fn new(shell: Shell, size: Size2, margin: f32) -> Self {
		let tree = SurfaceTree::new(size);
		Panel {
			pointer: watch::Sender::new(Pointer2D::new(tree.layout().clone(), margin)),
			tree,
			item: shell.item().clone(),
			shell,
			release_pos_offset: Vec3::ZERO,
			title: None,
			app_id: None,
			min_size: None,
			max_size: None,
			cursor: None,
			cursor_depth: Pointer2DDepth::Blend,
		}
	}
	/// the only way to change the tree, so the pointer always sees its layout
	fn edit_tree(&mut self, f: impl FnOnce(&mut SurfaceTree)) {
		f(&mut self.tree);
		let layout = self.tree.layout().clone();
		self.pointer.send_modify(|c| c.set_layout(layout));
	}
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Flatland {
	/// meters
	screen_size: Vec2F,
	screen_pose: Posef,
	// if the input is split away from the panel, where is it?
	split_input_surface: Option<InputSurface>,
	#[serde(skip)]
	pulling_split: bool,
	#[serde(skip)]
	touch_hovers: Vec<TouchHover>,

	derez_with_item: bool,
	#[serde(skip)]
	derez_with_item_temp: bool,

	#[serde(skip)]
	panel: Option<Panel>,

	/// pixels per meter
	density: f32,
	mouse_scroll_multiplier: f32,
}
impl Default for Flatland {
	fn default() -> Self {
		Self {
			screen_size: [0.21, 0.16].into(),
			screen_pose: Posef::default(),
			split_input_surface: None,
			pulling_split: false,
			touch_hovers: Vec::new(),

			derez_with_item: false,
			derez_with_item_temp: false,

			panel: None,

			density: 3000.0,
			mouse_scroll_multiplier: 1.0,
		}
	}
}
impl Migrate for Flatland {
	type Old = Self;
}
impl ClientState for Flatland {
	const APP_ID: &'static str = "org.stardustxr.Flatland";

	fn initial_state_update(&mut self) {
		use clap::Parser;

		/// Flat slab panel shell to place in the environment with basic operation
		#[derive(clap::Parser)]
		#[command(version, about, long_about = None)]
		struct Args {
			#[arg(short, long, default_value_t = false)]
			derez_with_item: bool,
		}

		self.derez_with_item = Args::parse().derez_with_item;
	}
}
impl Flatland {
	fn size_px(&self) -> Size2 {
		Size2 {
			x: (self.screen_size.x * self.density) as u32,
			y: (self.screen_size.y * self.density) as u32,
		}
	}
	/// a length in px as meters, see `layout` for the frames
	fn px_to_m(&self, px: Vec2) -> Vec2 {
		px / self.density
	}
	/// a point in px to spatial m on the screen
	fn px_to_local(&self, px: Vec2) -> Vec2 {
		layout::px_to_local(size_vec(self.size_px()), self.density, px)
	}
	fn set_size_px(&mut self, size: impl Into<Size2>) {
		self.screen_size = self.px_to_m(size_vec(size.into())).into();
		let size_px = self.size_px();
		if let Some(item) = &mut self.panel {
			item.edit_tree(|t| t.set_size(size_px));
		}
	}
	fn resize(&mut self, new_size: impl Into<Vec2F>) {
		let old_size_px = self.size_px();
		self.screen_size = new_size.into();
		let Some(item) = self.panel.as_ref() else {
			return;
		};
		let mut size_px = self.size_px();
		let min_size = item.min_size.unwrap_or([0; 2].into());
		let max_size = item.max_size.unwrap_or([u32::MAX; 2].into());
		size_px.x = size_px.x.clamp(min_size.x, max_size.x);
		size_px.y = size_px.y.clamp(min_size.y, max_size.y);

		if old_size_px.x != size_px.x || old_size_px.y != size_px.y {
			_ = item.item.request_toplevel_resize(size_px);
		}

		self.set_size_px(size_px);
	}

	fn pointer_event(&mut self, event: PointerEvent) {
		let m = self.mouse_scroll_multiplier;
		let Some(panel) = self.panel.as_mut() else {
			return;
		};
		let target = panel.pointer.borrow().target;
		match event {
			PointerEvent::Motion {
				surface,
				pos,
				claim,
			} => {
				let mut moved = false;
				panel.pointer.send_modify(|p| {
					// a hover can't take the pointer back from the mouse, only arriving or pressing can
					if claim {
						p.owner = PointerOwner::Spatial;
					}
					if p.owner == PointerOwner::Spatial {
						p.move_to(pos);
						p.send_motion(&panel.item, None, None);
						moved = true;
					}
				});
				if moved {
					panel.cursor_depth = Pointer2DDepth::On(surface);
				}
			}
			PointerEvent::Button { button, pressed } => {
				_ = panel.item.pointer_button(target, button, pressed, None);
			}
			PointerEvent::Scroll(v) => {
				_ = panel.item.pointer_scroll_pixels(
					target,
					[v.x * m, -v.y * m].into(),
					ScrollSource::Continuous,
					None,
				);
			}
			PointerEvent::ScrollStop => {
				_ = panel.item.pointer_scroll_stop(target, None);
			}
		}
	}

	fn touch_event(&mut self, event: TouchEvent) {
		let Some(panel) = &self.panel else {
			return;
		};
		match event {
			TouchEvent::Down { id, surface, pos } => {
				_ = panel
					.item
					.touch_down(surface, id, [pos.x, pos.y].into(), None);
			}
			TouchEvent::Move { id, pos } => {
				_ = panel.item.touch_move(id, [pos.x, pos.y].into(), None);
			}
			TouchEvent::Up { id } => {
				_ = panel.item.touch_up(id, None);
			}
		}
	}

	fn title(&self) -> String {
		let Some(item) = &self.panel else {
			return String::new();
		};
		let app_name = item
			.app_id
			.as_ref()
			.map(|id| id.split('.').next_back().unwrap_or_default());
		match (item.title.as_deref(), app_name) {
			(Some(title), Some(app_name)) if title != app_name => format!("{title} - {app_name}"),
			(Some(title), _) => title.to_string(),
			(None, Some(app_name)) => app_name.to_string(),
			(None, None) => String::new(),
		}
	}
}

impl Reify for Flatland {
	fn reify(
		&self,
		context: &Context,
		_tasks: impl Tasker<Self>,
		_props: (),
	) -> impl Element<Self> {
		let panel = self.panel.as_ref();
		let split = self.split_input_surface.as_ref();
		let size = self.screen_size;
		let slab_shape = Shape::Box {
			size: [size.x, size.y, TOPLEVEL_THICKNESS].into(),
		};
		let surfaces = |layer| {
			let layout = match panel {
				Some(panel) => panel.tree.layout().clone(),
				None => SurfaceTree::new(self.size_px()).layout().clone(),
			};
			let (visuals, planes) = match layer {
				Layer::Screen { planes } => (true, planes),
				Layer::SplitInput => (false, true),
			};
			let debug = (layer == Layer::SplitInput).then(DebugSettings::default);
			let m = self.mouse_scroll_multiplier;
			let surface = |s: &Placed| {
				let id = s.id;
				let has_input = !s.input.is_empty();
				let t = s.thickness;
				let size = self.px_to_m(s.max - s.min);
				let scl = size.extend(t);
				Entity::new(Shape::Box { size: scl.into() })
					.pos(
						self.px_to_local((s.min + s.max) / 2.0)
							.extend(s.front - t / 2.0),
					)
					// keyboard
					.component(has_input.then(|| {
						let item = panel.map(|p| p.item.clone());
						KeyboardHandler::<Self>::new().on_key_async(move |key, timestamp| {
							if let Some(item) = &item {
								_ = item.key(
									id,
									key.keycode,
									key.pressed,
									ModifierState {
										depressed: key.modifiers.depressed,
										latched: key.modifiers.latched,
										locked: key.modifiers.locked,
										layout_group: key.modifiers.layout_group,
									},
									key.keymap,
									timestamp,
								);
							}
						})
					}))
					// relative mouse, async so input reaches the app without waiting on a frame
					.component(panel.filter(|_| has_input).map(|p| {
						let (item, pointer) = (p.item.clone(), p.pointer.clone());
						MouseHandler::<Self>::new()
							.on_motion_async({
								let (item, pointer) = (item.clone(), pointer.clone());
								move |motion, timestamp| {
									// sent from inside the modify so a button can't reach a surface before its motion does
									pointer.send_modify(|p| {
										p.move_by(&item, vec2(motion.x, -motion.y), timestamp)
									});
								}
							})
							.on_motion(|state, _, _| {
								// the async side already moved it, this only switches how deep it's drawn
								state.with_panel(|p| p.cursor_depth = Pointer2DDepth::Blend)
							})
							.on_button_async({
								let (item, pointer) = (item.clone(), pointer.clone());
								move |button, pressed, timestamp| {
									let target = pointer.borrow().target;
									_ = item.pointer_button(target, button, pressed, timestamp);
								}
							})
							.on_scroll_discrete_async({
								let (item, pointer) = (item.clone(), pointer.clone());
								move |v, source, timestamp| {
									let target = pointer.borrow().target;
									_ = item.pointer_scroll_discrete(
										target,
										[v.x * m, -v.y * m].into(),
										scroll_source(source),
										timestamp,
									);
								}
							})
							.on_scroll_continuous_async(move |v, source, timestamp| {
								let target = pointer.borrow().target;
								_ = item.pointer_scroll_pixels(
									target,
									[v.x * m, -v.y * m].into(),
									scroll_source(source),
									timestamp,
								);
							})
					}))
					.build()
					// the app's pixels
					.maybe_child(panel.filter(|_| visuals).map(|p| {
						SurfaceModel::new(&p.shell, id, panel_resource(), "Panel")
							.scl(scl)
							.build()
					}))
					// placeholder until a panel is accepted
					.maybe_child(
						(visuals && panel.is_none())
							.then(|| Model::namespaced(Self::APP_ID, "panel").scl(scl).build()),
					)
			};
			let density = self.density;
			Spatial::default()
				.build()
				// all spatial pointer and touch input, one field for every surface
				// TODO: somehow get timestamps for these events
				.maybe_child(planes.then(|| {
					Entity::new(input_shape(&layout, density))
						.component(
							PanelInput::<Self>::new(layout.clone(), density)
								.debug(debug)
								.on_pointer(|state, e| state.pointer_event(e))
								.on_touch(|state, e| state.touch_event(e))
								.on_hover(|state, hovers| state.touch_hovers = hovers),
						)
						.build()
				}))
				// touch rings stay on the screen even when the input is split off
				.maybe_child(visuals.then(|| {
					let accent = context.accent_color.color();
					let rings = self
						.touch_hovers
						.iter()
						.filter_map(|h| {
							let front = layout.get(h.surface)?.front;
							Some(h.ring(self.px_to_local(h.pos).extend(front), accent))
						})
						.collect::<Vec<_>>();
					Lines::new(rings).build()
				}))
				.stable_children(
					layout
						.placed
						.iter()
						.map(|s| (s.id, surface(s)))
						.collect::<FxHashMap<_, _>>(),
				)
		};

		InitialPanelPlacement
			.build()
			// split input tethers
			.maybe_child(split.map(|split| {
				Lines::new(self.tether_points(split).into_iter().map(|[a, b]| {
					line_from_points(vec![a, b])
						.thickness(0.001)
						.color(rgba_linear!(1.0, 1.0, 1.0, 0.15))
				}))
				.build()
			}))
			// split input
			.maybe_child(split.map(|split| {
				ResizeHandles::<Self> {
					pose: split.pose,
					size,
					min_size: Some(size),
					max_size: Some(size),
					on_change: CloneFnWrapper(Arc::new(|state, pose, _| state.move_split(pose))),
				}
				.build()
				.vanish(|t| {
					t.pose(self.screen_pose, merge_curve().via(mix_pose))
						.size(self.screen_size, merge_curve())
				})
				.child(
					Entity::new(slab_shape.clone())
						.component(Derezzable::<Self>::new(|state| state.set_split(None)))
						.build(),
				)
				.child(surfaces(Layer::SplitInput))
				// split cursor
				.maybe_child(panel.filter(|p| p.cursor.is_some()).map(|p| {
					let ring = circle(16, 0.0, 0.003)
						.thickness(0.001)
						.color(rgba_linear!(1.0, 1.0, 1.0, 1.0))
						.transform(Mat4::from_rotation_x(FRAC_PI_2));
					let pos = self.px_to_local(p.pointer.borrow().pos);
					Lines::new([ring]).pos(pos.extend(0.001)).build()
				}))
			}))
			// screen
			.child(
				ResizeHandles::<Self> {
					pose: self.screen_pose,
					size,
					min_size: panel
						.and_then(|p| p.min_size)
						.map(|s| self.px_to_m(size_vec(s)).into()),
					max_size: panel
						.and_then(|p| p.max_size)
						.map(|s| self.px_to_m(size_vec(s)).into()),
					on_change: CloneFnWrapper(Arc::new(|state, pose, size| {
						state.screen_pose = pose;
						state.resize(size);
					})),
				}
				.build()
				// slab
				.child({
					let context = context.clone();
					Entity::new(slab_shape)
						// no Poseable here, ResizeHandles already serves one for this plane in the right space
						.component(Derezzable::<Self>::new(move |state| {
							if let Some(panel) = &state.panel {
								state.derez_with_item_temp = true;
								_ = panel.item.close_toplevel();
							} else {
								context.stop();
							}
						}))
						.component(PanelItemAcceptor::<Self>::new(
							|state, shell, spawned_for_item| {
								_ = shell.item().request_toplevel_resize(state.size_px());
								state.derez_with_item_temp |= spawned_for_item;
								let margin = CURSOR_HULL_MARGIN * state.density;
								state.panel = Some(Panel::new(shell, state.size_px(), margin));
							},
						))
						.build()
				})
				// eject handle
				.maybe_child(panel.map(|_| {
					Handle::new([0.0, -size.y / 2.0, 0.0], |state: &mut Self, pos| {
						state.with_panel(|p| p.release_pos_offset = pos.into())
					})
					.on_release(|state: &mut Self, _| state.panel = None)
					.head_offset(HANDLE_HEAD_OFFSET)
					.build()
				}))
				// split handle
				.maybe_child((split.is_none() || self.pulling_split).then(|| {
					Handle::new(
						[size.x / 2.0 - HANDLE_RADIUS, -size.y / 2.0, 0.0],
						|state: &mut Self, pos| {
							state.pulling_split = true;
							state.pull_split(pos.into());
						},
					)
					.on_release(|state: &mut Self, _| state.pulling_split = false)
					.head_offset(HANDLE_HEAD_OFFSET)
					.build()
				}))
				// panel shell
				.maybe_child(panel.map(|panel| {
					let context = context.clone();
					PanelShell::new(&panel.shell, move |state: &mut Self| {
						state.panel = None;
						if state.derez_with_item || state.derez_with_item_temp {
							context.stop();
						}
					})
					.on_toplevel_resolution_changed(|state: &mut Self, _, size| {
						state.set_size_px(size)
					})
					.on_toplevel_max_size_changed(|state: &mut Self, _, size| {
						state.with_panel(|p| p.max_size = size);
						state.resize(state.screen_size);
					})
					.on_toplevel_min_size_changed(|state: &mut Self, _, size| {
						state.with_panel(|p| p.min_size = size);
						state.resize(state.screen_size);
					})
					.on_toplevel_app_id_changed(|state: &mut Self, _, app_id| {
						state.with_panel(|p| p.app_id = Some(app_id))
					})
					.on_toplevel_title_changed(|state: &mut Self, _, title| {
						state.with_panel(|p| p.title = Some(title))
					})
					.cursor_visuals_changed(|state: &mut Self, _, geometry| {
						state.with_panel(|p| p.cursor = geometry)
					})
					.new_child(|state: &mut Self, _, info| {
						state.with_panel(|p| p.edit_tree(|t| t.add(info)))
					})
					.child_moved(|state: &mut Self, _, id, geometry| {
						state.with_panel(|p| p.edit_tree(|t| t.move_child(id, geometry)))
					})
					.child_removed(|state: &mut Self, _, id| {
						state.with_panel(|p| p.edit_tree(|t| t.remove(id)))
					})
					.pos(vec3(0.0, 0.0, TOPLEVEL_THICKNESS) + panel.release_pos_offset)
					.build()
				}))
				// close button
				// .child({
				// 	let context = context.clone();
				// 	ExposureButton::<Self> {
				// 		transform: Transform::from_translation([
				// 			size.x / 2.0,
				// 			size.y / -2.0,
				// 			TOPLEVEL_THICKNESS / 2.0,
				// 		]),
				// 		thickness: TOPLEVEL_THICKNESS,
				// 		gain: 2.0,
				// 		on_click: FnWrapper(Box::new(move |state: &mut Self| {
				// 			if let Some(panel) = &state.panel {
				// 				_ = panel.item.close_toplevel();
				// 			} else {
				// 				context.stop();
				// 			}
				// 		})),
				// 	}
				// 	.build()
				// })
				// side text
				.child(
					Text::new(self.title())
						.character_height(TOPLEVEL_THICKNESS * 0.75)
						.align_x(XAlign::Left)
						.align_y(YAlign::Center)
						.bounds(TextBounds {
							bounds: [size.y, TOPLEVEL_THICKNESS].into(),
							fit: TextFit::Squeeze,
							anchor_align_x: XAlign::Left,
							anchor_align_y: YAlign::Bottom,
						})
						.pos([
							size.x / 2.0 + 0.0005,
							size.y / 2.0 - 0.001,
							TOPLEVEL_THICKNESS / 2.0,
						])
						.rot(Quat::from_rotation_z(-FRAC_PI_2) * Quat::from_rotation_x(-FRAC_PI_2))
						.build(),
				)
				.child(surfaces(Layer::Screen {
					planes: split.is_none(),
				}))
				// cursor
				.maybe_child(panel.zip(self.cursor_placement()).map(
					|(panel, (pos, cursor_size, z))| {
						// a spring since the target moves every frame the mouse does, an eased curve would
						// restart each time and never arrive
						let blend = panel.cursor_depth == Pointer2DDepth::Blend;
						Spatial::default()
							.pos(vec3(0.0, 0.0, z))
							.build()
							.animation(|a| {
								if blend {
									a._0(spring(CURSOR_DEPTH_SPRING, 0.0))
								} else {
									a
								}
							})
							.child(
								SurfaceModel::new(
									&panel.shell,
									SurfaceUpdateTarget::Cursor,
									panel_resource(),
									"Panel",
								)
								.pos(pos.extend(CURSOR_THICKNESS / 2.0))
								.scl(cursor_size.extend(CURSOR_THICKNESS))
								.build(),
							)
					},
				)),
			)
	}
}

fn scroll_source(source: AsteroidsScrollSource) -> ScrollSource {
	match source {
		AsteroidsScrollSource::Wheel => ScrollSource::Wheel,
		AsteroidsScrollSource::Finger => ScrollSource::Touch,
		AsteroidsScrollSource::Continuous => ScrollSource::Continuous,
		AsteroidsScrollSource::WheelTilt => ScrollSource::WheelTilt,
	}
}

impl Flatland {
	fn with_panel(&mut self, f: impl FnOnce(&mut Panel)) {
		if let Some(panel) = &mut self.panel {
			f(panel);
		}
	}

	fn cursor_depth(&self) -> Option<f32> {
		let panel = self.panel.as_ref()?;
		let geometry = panel.cursor?;
		let pointer = panel.pointer.borrow();
		if let Pointer2DDepth::On(id) = panel.cursor_depth
			&& let Some(s) = pointer.layout.get(id)
		{
			return Some(s.front);
		}
		// the cursor's origin is its hotspot, offset into the image
		let (hotspot, size) = geometry_vecs(geometry);
		let min = pointer.pos - hotspot;
		let margin = CURSOR_DEPTH_MARGIN * self.density;
		Some(pointer.layout.depth(min, min + size, margin))
	}

	/// the cursor's (center, size) on the screen and depth above it, in meters
	fn cursor_placement(&self) -> Option<(Vec2, Vec2, f32)> {
		let panel = self.panel.as_ref()?;
		let geometry = panel.cursor?;
		let (hotspot, size) = geometry_vecs(geometry);
		let min = panel.pointer.borrow().pos - hotspot;
		Some((
			self.px_to_local(min + size / 2.0),
			self.px_to_m(size),
			self.cursor_depth()?,
		))
	}
}

impl Flatland {
	/// tether endpoints (split corner, screen corner), near the screen each corner leads to its match
	fn tether_points(&self, split: &InputSurface) -> Vec<[Vec3; 2]> {
		let corner = |pose: Posef, x: f32, y: f32| {
			let offset = vec3(x * self.screen_size.x, y * self.screen_size.y, 0.0) / 2.0;
			Vec3::from(pose.position) + Quat::from(pose.orientation) * offset
		};
		let near = Vec3::from(split.pose.position).distance(self.screen_pose.position.into()) < 0.1;
		// (x, split y, screen y)
		let tethers: &[(f32, f32, f32)] = if near {
			&[
				(-1.0, 1.0, 1.0),
				(1.0, 1.0, 1.0),
				(-1.0, -1.0, -1.0),
				(1.0, -1.0, -1.0),
			]
		} else {
			&[(-1.0, 1.0, -1.0), (1.0, 1.0, -1.0)]
		};
		tethers
			.iter()
			.map(|&(x, split_y, screen_y)| {
				[
					corner(split.pose, x, split_y),
					corner(self.screen_pose, x, screen_y),
				]
			})
			.collect()
	}

	fn pull_split(&mut self, pos: Vec3) {
		let d = pos - vec3(-self.screen_size.x, -self.screen_size.y, 0.0) / 2.0;
		if d.length() < 0.05 {
			self.set_split(None);
			return;
		}
		let gap = 0.03;
		// hinged on the bottom edge, so only the drag direction in the yz plane matters
		let r = Quat::from_rotation_x(-d.z.atan2(-d.y));
		let center = vec3(0.0, -self.screen_size.y / 2.0, 0.0)
			+ r * vec3(0.0, -(gap + self.screen_size.y / 2.0), 0.0);
		let q = Quat::from(self.screen_pose.orientation);
		self.set_split(Some(InputSurface {
			pose: Posef {
				position: (Vec3::from(self.screen_pose.position) + q * center).into(),
				orientation: (q * r).into(),
			},
		}));
	}

	fn set_split(&mut self, split: Option<InputSurface>) {
		// the touch planes that reported these are about to be replaced
		if split.is_some() != self.split_input_surface.is_some() {
			self.touch_hovers.clear();
		}
		self.split_input_surface = split;
	}

	fn move_split(&mut self, pose: Posef) {
		let d = Vec3::from(pose.position).distance(self.screen_pose.position.into());
		if d < 0.05 {
			self.set_split(None);
		} else if let Some(split) = &mut self.split_input_surface {
			split.pose = pose;
		}
	}
}
