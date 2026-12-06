//! Shared page navigation for the editor and the text/form preview.

use eframe::egui::{self, PointerButton, Pos2, Vec2, scroll_area::ScrollSource};

#[derive(Clone, Copy)]
struct Navigation {
    zoom: f32,
    offset: Vec2,
    grabbed_at: Option<Pos2>,
}

pub(super) fn page_view(
    ui: &mut egui::Ui,
    key: (usize, bool),
    size: [f32; 2],
    rotation: u8,
    zoom: &mut f32,
    draw: impl FnOnce(&mut egui::Ui, f32),
) {
    let viewport = ui.available_rect_before_wrap();
    let area = viewport.size().max(Vec2::splat(1.));
    let [w, h] = size;
    let page = if rotation % 2 == 1 {
        egui::vec2(h, w)
    } else {
        egui::vec2(w, h)
    };
    let fit = (area.x / page.x).min(area.y / page.y).max(0.001);
    let id = ui.make_persistent_id(("pdf-navigation", key));
    let mut nav = ui
        .data_mut(|data| data.get_temp::<Navigation>(id))
        .unwrap_or(Navigation {
            zoom: 1.,
            offset: Vec2::ZERO,
            grabbed_at: None,
        });
    let enabled = ui.is_enabled()
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.memory(|m| m.allows_interaction(ui.layer_id()));
    let hovered = enabled && ui.rect_contains_pointer(viewport);
    let (pointer, press_origin, down, delta) = ui.input(|i| {
        (
            i.pointer.interact_pos(),
            i.pointer
                .button_pressed(PointerButton::Middle)
                .then(|| i.pointer.press_origin())
                .flatten(),
            i.pointer.button_down(PointerButton::Middle),
            i.zoom_delta(),
        )
    });

    // Wheel zoom follows the pointer. Toolbar zoom keeps the view centered.
    let mut anchor = area * 0.5;
    if hovered
        && delta != 1.
        && let Some(pos) = pointer
    {
        anchor = pos - viewport.min;
        *zoom *= delta;
    }
    *zoom = zoom.clamp(0.5, 6.);
    let scale = fit * *zoom;
    let paper = page * scale;
    if nav.zoom != *zoom {
        // A centered page can become scrollable on one axis before the other.
        let old_margin = (area - page * (fit * nav.zoom)).max(Vec2::ZERO) * 0.5;
        let margin = (area - paper).max(Vec2::ZERO) * 0.5;
        nav.offset = (nav.offset + anchor - old_margin) * (*zoom / nav.zoom) + margin - anchor;
        nav.zoom = *zoom;
    }
    if let Some(origin) = press_origin {
        nav.grabbed_at = (enabled
            && viewport.contains(origin)
            && ui.ctx().layer_id_at(origin) == Some(ui.layer_id()))
        .then_some(origin);
    }
    if enabled && let (Some(previous), Some(pos)) = (nav.grabbed_at, pointer) {
        nav.offset += previous - pos;
        nav.grabbed_at = Some(pos);
    }
    if !down || !enabled {
        nav.grabbed_at = None;
    }
    nav.offset = nav.offset.clamp(Vec2::ZERO, (paper - area).max(Vec2::ZERO));

    // Leave primary dragging to annotations, signatures and form controls.
    let source = if enabled {
        ScrollSource::SCROLL_BAR | ScrollSource::MOUSE_WHEEL
    } else {
        ScrollSource::NONE
    };
    // Subpixel rounding must not create scrollbars on a fitted page.
    let axes = [paper.x > area.x + 0.5, paper.y > area.y + 0.5];
    let output = egui::ScrollArea::new(axes)
        .id_salt(("pdf-paper", key))
        .auto_shrink([false, false])
        .scroll_source(source)
        .scroll_offset(nav.offset)
        .show(ui, |ui| {
            ui.add_space(((area.y - paper.y) * 0.5).max(0.));
            draw(ui, scale);
        });
    nav.offset = output.state.offset;
    if nav.grabbed_at.is_some() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    }
    ui.data_mut(|data| data.insert_temp(id, nav));
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Rect, pos2, vec2};

    fn frame(ctx: &egui::Context, zoom: &mut f32, rotation: u8, events: Vec<Event>) -> Rect {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600., 400.))),
            events,
            ..Default::default()
        };
        let mut paper = Rect::NOTHING;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    page_view(ui, (0, false), [200., 300.], rotation, zoom, |ui, scale| {
                        let size = if rotation % 2 == 1 {
                            vec2(300., 200.)
                        } else {
                            vec2(200., 300.)
                        } * scale;
                        let (_, outer) =
                            ui.allocate_space(vec2(ui.available_width().max(size.x), size.y));
                        paper = Rect::from_center_size(outer.center(), size);
                    });
                });
        });
        paper
    }

    #[test]
    fn fit_centers_rotated_pages_and_zoom_preserves_pointer_anchor() {
        let ctx = egui::Context::default();
        let mut zoom = 1.;
        let fit = frame(&ctx, &mut zoom, 0, vec![]);
        assert!(fit.center().distance(pos2(300., 200.)) < 1.);
        assert!((fit.height() - 400.).abs() < 1.);
        let anchor = pos2(320., 125.);
        let enlarged = frame(
            &ctx,
            &mut zoom,
            0,
            vec![Event::PointerMoved(anchor), Event::Zoom(3.)],
        );
        assert!((enlarged.min + (anchor - fit.min) * 3.).distance(anchor) < 1.);
        let rotated = frame(&ctx, &mut zoom, 1, vec![Event::Zoom(1. / 3.)]);
        assert!(rotated.min.distance(Pos2::ZERO) < 1.);
        assert!(rotated.max.distance(pos2(600., 400.)) < 1.);
    }

    #[test]
    fn ctrl_wheel_zooms_and_plain_wheel_scrolls() {
        let ctx = egui::Context::default();
        let mut zoom = 2.;
        let wheel = |modifiers| Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0., -6.),
            modifiers,
        };
        frame(
            &ctx,
            &mut zoom,
            1,
            vec![Event::PointerMoved(pos2(300., 200.))],
        );
        frame(
            &ctx,
            &mut zoom,
            1,
            vec![wheel(egui::Modifiers::CTRL | egui::Modifiers::COMMAND)],
        );
        assert!(zoom < 2.);
        let before = zoom;
        let paper = frame(&ctx, &mut zoom, 1, vec![wheel(egui::Modifiers::NONE)]);
        let scrolled = frame(&ctx, &mut zoom, 1, vec![]);
        assert_eq!(zoom, before);
        assert!(scrolled.top() < paper.top());
        egui::Popup::open_id(&ctx, egui::Id::new("test-menu"));
        frame(&ctx, &mut zoom, 1, vec![Event::Zoom(1.5)]);
        assert_eq!(zoom, before);
    }

    #[test]
    fn middle_grab_moves_paper_until_release_and_left_drag_does_not() {
        let ctx = egui::Context::default();
        let mut zoom = 2.;
        let start = pos2(300., 200.);
        let end = pos2(350., 220.);
        let button = |pos, button, pressed| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let initial = frame(&ctx, &mut zoom, 1, vec![Event::PointerMoved(start)]);
        frame(
            &ctx,
            &mut zoom,
            1,
            vec![button(start, PointerButton::Middle, true)],
        );
        let moved = frame(&ctx, &mut zoom, 1, vec![Event::PointerMoved(end)]);
        assert!((initial.min + (end - start)).distance(moved.min) < 1.);
        frame(
            &ctx,
            &mut zoom,
            1,
            vec![button(end, PointerButton::Middle, false)],
        );
        frame(
            &ctx,
            &mut zoom,
            1,
            vec![button(end, PointerButton::Primary, true)],
        );
        let left = frame(&ctx, &mut zoom, 1, vec![Event::PointerMoved(start)]);
        assert!(moved.min.distance(left.min) < 1.);
    }
}
