//! Coordinate frames, and where each is used:
//!
//! - **px**: toplevel pixels, origin at the toplevel's top left, +Y down. The surface tree,
//!   [`Layout`], [`Pointer2D`] and the cursor all live here.
//! - **surface px**: px with the origin at one surface's top left ([`Placed::min`]).
//!   What the app expects for touch and pointer positions.
//! - **spatial m**: meters with the origin at the parent's center, +Y up. What every element
//!   is positioned in; the screen's surfaces are parented to its center.
//!
//! Lengths only differ between px and m by density; points also flip Y and move the origin.

use crate::{CHILD_THICKNESS, INPUTLESS_CHILD_THICKNESS, TOPLEVEL_THICKNESS};
use glam::{Vec2, vec2};
use stardust_xr_fusion::types::{Size2, Timestamp};
use stardust_xr_panels::panel_item::{ChildState as ChildInfo, Geometry, PanelItem, SurfaceId};
use std::sync::Arc;

#[derive(Debug)]
pub struct ChildState {
	pub info: ChildInfo,
	pub children: Vec<ChildState>,
}

/// the tree as the app sent it, re-placed on every change so the layout is never stale
#[derive(Debug)]
pub struct SurfaceTree {
	size: Size2,
	children: Vec<ChildState>,
	layout: Arc<Layout>,
}
impl SurfaceTree {
	pub fn new(size: Size2) -> Self {
		SurfaceTree {
			size,
			children: Vec::new(),
			layout: Arc::new(Layout::new(size, &[])),
		}
	}
	pub fn layout(&self) -> &Arc<Layout> {
		&self.layout
	}
	pub fn set_size(&mut self, size: Size2) {
		self.size = size;
		self.layout = Arc::new(Layout::new(self.size, &self.children));
	}
	pub fn add(&mut self, info: ChildInfo) {
		add_child(&mut self.children, info);
		self.layout = Arc::new(Layout::new(self.size, &self.children));
	}
	pub fn move_child(&mut self, id: u64, geometry: Geometry) {
		update_child_geometry(&mut self.children, id, geometry);
		self.layout = Arc::new(Layout::new(self.size, &self.children));
	}
	pub fn remove(&mut self, id: u64) {
		remove_child(&mut self.children, id);
		self.layout = Arc::new(Layout::new(self.size, &self.children));
	}
}

fn add_child(children: &mut Vec<ChildState>, info: ChildInfo) {
	let siblings = match info.parent {
		SurfaceId::Toplevel => children,
		SurfaceId::Child { id } => match find_mut(children, id) {
			Some(parent) => &mut parent.children,
			None => {
				tracing::warn!(
					child_id = info.id,
					parent_id = id,
					"add_child: parent surface not found, dropping child"
				);
				return;
			}
		},
	};
	siblings.push(ChildState {
		info,
		children: Vec::new(),
	});
}
fn update_child_geometry(children: &mut [ChildState], id: u64, geometry: Geometry) {
	match find_mut(children, id) {
		Some(child) => child.info.geometry = geometry,
		None => tracing::warn!(id, "update_child_geometry: surface not found"),
	}
}
fn remove_child(children: &mut Vec<ChildState>, id: u64) {
	if !remove_child_inner(children, id) {
		tracing::warn!(id, "remove_child: surface not found");
	}
}

fn find_mut(children: &mut [ChildState], id: u64) -> Option<&mut ChildState> {
	for child in children {
		if child.info.id == id {
			return Some(child);
		}
		if let Some(found) = find_mut(&mut child.children, id) {
			return Some(found);
		}
	}
	None
}
fn remove_child_inner(children: &mut Vec<ChildState>, id: u64) -> bool {
	let mut found = false;
	children.retain_mut(|child| {
		if child.info.id == id {
			found = true;
			return false;
		}
		found |= remove_child_inner(&mut child.children, id);
		true
	});
	found
}

pub fn size_vec(size: Size2) -> Vec2 {
	vec2(size.x as f32, size.y as f32)
}
/// a point in px to spatial m, relative to the toplevel's center
pub fn px_to_local(size: Vec2, density: f32, px: Vec2) -> Vec2 {
	(px - size / 2.0) * vec2(1.0, -1.0) / density
}
/// a point in spatial m, relative to the toplevel's center, to px
pub fn local_to_px(size: Vec2, density: f32, local: Vec2) -> Vec2 {
	local * vec2(1.0, -1.0) * density + size / 2.0
}
/// a geometry's origin (its offset from its parent) and size, in px
pub fn geometry_vecs(geometry: Geometry) -> (Vec2, Vec2) {
	let origin = geometry.origin;
	(
		vec2(origin.x as f32, origin.y as f32),
		size_vec(geometry.size),
	)
}

/// nudges stacked siblings apart so they don't z-fight
const Z_STEP: f32 = 0.0005;

/// a surface flattened out of the tree, in toplevel px (+Y down) and meters of depth
#[derive(Debug, Clone)]
pub struct Placed {
	pub id: SurfaceId,
	pub min: Vec2,
	pub max: Vec2,
	pub input: Vec<(Vec2, Vec2)>,

	pub thickness: f32,
	pub front: f32,
	/// where the cursor rises from as it nears this surface
	pub under: f32,
}

#[derive(Debug)]
pub struct Layout {
	pub placed: Vec<Placed>,
	/// the area the cursor can roam, spanning every surface with input including the gaps between them
	pub hull: Vec<Vec2>,
}
impl Layout {
	pub fn new(size: Size2, children: &[ChildState]) -> Self {
		let placed = place(size, children);
		Layout {
			hull: hull(&placed),
			placed,
		}
	}
	/// the toplevel's size, px
	pub fn size(&self) -> Vec2 {
		self.placed[0].max
	}
	pub fn get(&self, id: SurfaceId) -> Option<&Placed> {
		self.placed.iter().find(|s| s.id == id)
	}
	pub fn clamp(&self, p: Vec2, margin: f32) -> Vec2 {
		let hull = &self.hull;
		if hull.len() < 3 {
			return hull.first().copied().unwrap_or(p);
		}
		let edges = || hull.iter().zip(hull.iter().cycle().skip(1));
		if edges().all(|(&a, &b)| cross(a, b, p) >= 0.0) {
			return p;
		}
		let q = edges()
			.map(|(&a, &b)| {
				let ab = b - a;
				a + ab * ((p - a).dot(ab) / ab.length_squared()).clamp(0.0, 1.0)
			})
			.min_by(|a, b| a.distance_squared(p).total_cmp(&b.distance_squared(p)))
			.unwrap();
		q + (p - q).clamp_length_max(margin)
	}
	/// topmost surface whose input region the hotspot is in
	pub fn target(&self, p: Vec2) -> Option<SurfaceId> {
		self.placed
			.iter()
			.filter(|s| {
				s.input
					.iter()
					.any(|&(min, max)| p.cmpge(min).all() && p.cmple(max).all())
			})
			.max_by(|a, b| a.front.total_cmp(&b.front))
			.map(|s| s.id)
	}
	/// the cursor rises onto anything within `margin` px of its rect before it gets there,
	/// so it never sinks into a surface it's crossing onto
	pub fn depth(&self, min: Vec2, max: Vec2, margin: f32) -> f32 {
		self.placed
			.iter()
			.map(|s| {
				let gap = (s.min - max).max(min - s.max).max(Vec2::ZERO).length();
				let w = if gap <= 0.0 {
					1.0
				} else {
					(1.0 - gap / margin).max(0.0)
				};
				let w = w * w * (3.0 - 2.0 * w);
				s.under + (s.front - s.under) * w
			})
			.fold(f32::MIN, f32::max)
	}
}

/// what's driving the one pointer, so a hovering hand doesn't fight the mouse every frame
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerOwner {
	/// takes it back on any motion
	Mouse,
	/// a ray, pinch or tip, takes it back by arriving or pressing a button
	Spatial,
}

#[derive(Debug, Clone)]
pub struct Pointer2D {
	/// toplevel px
	pub pos: Vec2,
	/// stays put while the cursor crosses gaps between surfaces
	pub target: SurfaceId,
	pub owner: PointerOwner,

	pub layout: Arc<Layout>,
	/// px past the hull
	margin: f32,
}
impl Pointer2D {
	pub fn new(layout: Arc<Layout>, margin: f32) -> Self {
		Pointer2D {
			pos: Vec2::ZERO,
			target: SurfaceId::Toplevel,
			owner: PointerOwner::Mouse,
			layout,
			margin,
		}
	}
	pub fn set_layout(&mut self, layout: Arc<Layout>) {
		self.pos = layout.clamp(self.pos, self.margin);
		if layout.get(self.target).is_none() {
			self.target = SurfaceId::Toplevel;
		}
		self.layout = layout;
	}
	pub fn origin(&self, id: SurfaceId) -> Option<Vec2> {
		self.layout.get(id).map(|s| s.min)
	}
	pub fn move_to(&mut self, p: Vec2) {
		self.pos = self.layout.clamp(p, self.margin);
		if let Some(id) = self.layout.target(self.pos) {
			self.target = id;
		}
	}
	/// relative motion, always from the mouse
	pub fn move_by(&mut self, item: &PanelItem, d: Vec2, timestamp: Option<Timestamp>) {
		self.owner = PointerOwner::Mouse;
		self.move_to(self.pos + d);
		self.send_motion(item, Some(d), timestamp);
	}
	pub fn send_motion(&self, item: &PanelItem, delta: Option<Vec2>, timestamp: Option<Timestamp>) {
		let Some(local) = self.origin(self.target).map(|o| self.pos - o) else {
			return;
		};
		let _ = item.pointer_motion(
			self.target,
			delta.map(|d| [d.x, d.y].into()),
			[local.x, local.y].into(),
			timestamp,
		);
	}
}

fn place(size: Size2, children: &[ChildState]) -> Vec<Placed> {
	let max = size_vec(size);
	let t = TOPLEVEL_THICKNESS;
	let mut placed = vec![Placed {
		id: SurfaceId::Toplevel,
		min: Vec2::ZERO,
		max,
		input: vec![(Vec2::ZERO, max)],
		thickness: t,
		front: t / 2.0,
		under: t / 2.0,
	}];
	place_children(&mut placed, 0, children);
	placed
}
fn place_children(placed: &mut Vec<Placed>, parent: usize, children: &[ChildState]) {
	let (origin, pf, pu) = {
		let p = &placed[parent];
		(p.min, p.front, p.under)
	};
	let mut sorted = children.iter().collect::<Vec<_>>();
	sorted.sort_by_key(|c| c.info.z_order);
	let below = sorted.iter().filter(|c| c.info.z_order < 0).count();
	for (i, child) in sorted.into_iter().enumerate() {
		let (offset, size) = geometry_vecs(child.info.geometry);
		let min = origin + offset;
		let t = if child.info.input_regions.is_empty() {
			INPUTLESS_CHILD_THICKNESS
		} else {
			CHILD_THICKNESS
		};
		// below the parent recesses just behind its front face so the parent covers it
		let (front, under) = if i < below {
			(pf - Z_STEP * (below - i) as f32, pu)
		} else {
			(pf + t + Z_STEP * (i - below) as f32, pf)
		};
		placed.push(Placed {
			id: SurfaceId::Child { id: child.info.id },
			min,
			max: min + size,
			input: child
				.info
				.input_regions
				.iter()
				// clipped to the surface like wayland says, an unset input region is infinite
				.filter_map(|r| {
					let o = min + vec2(r.origin.x, r.origin.y);
					let (lo, hi) = (o.max(min), (o + vec2(r.size.x, r.size.y)).min(min + size));
					lo.cmplt(hi).all().then_some((lo, hi))
				})
				.collect(),
			thickness: t,
			front,
			under,
		});
		place_children(placed, placed.len() - 1, &child.children);
	}
}

fn cross(o: Vec2, a: Vec2, b: Vec2) -> f32 {
	(a - o).perp_dot(b - o)
}

fn hull(placed: &[Placed]) -> Vec<Vec2> {
	let mut pts = placed
		.iter()
		.filter(|s| !s.input.is_empty())
		.flat_map(|s| [s.min, vec2(s.max.x, s.min.y), s.max, vec2(s.min.x, s.max.y)])
		.collect::<Vec<_>>();
	pts.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
	pts.dedup();
	if pts.len() < 3 {
		return pts;
	}

	let mut h: Vec<Vec2> = Vec::with_capacity(pts.len() * 2);
	for &p in &pts {
		while h.len() >= 2 && cross(h[h.len() - 2], h[h.len() - 1], p) <= 0.0 {
			h.pop();
		}
		h.push(p);
	}
	let lower = h.len() + 1;
	for &p in pts.iter().rev().skip(1) {
		while h.len() >= lower && cross(h[h.len() - 2], h[h.len() - 1], p) <= 0.0 {
			h.pop();
		}
		h.push(p);
	}
	h.pop();
	h
}
