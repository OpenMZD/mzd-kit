// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed-size widget for the live CMU frame.
//!
//! `iced::widget::image` measures its handle during layout, and the tiny-skia backend stores a full
//! copy of every measured handle until the next draw. Each guest frame has a new handle, so a window
//! that is laid out but not drawn (hidden or minimized) grows by ~1.5 MB per frame. The size here is
//! constant, so layout never touches the image and frames are only cached when they are drawn.

use iced::advanced::image::{self, Renderer as _};
use iced::advanced::widget::Tree;
use iced::advanced::{Layout, Widget, layout, mouse, renderer};
use iced::{Element, Length, Rectangle, Renderer, Size, Theme};

pub(super) struct ScreenImage {
    pub(super) handle: image::Handle,
    pub(super) size: Size,
    pub(super) filter: image::FilterMethod,
}

impl<Message> Widget<Message, Theme, Renderer> for ScreenImage {
    fn size(&self) -> Size<Length> {
        Size::new(
            Length::Fixed(self.size.width),
            Length::Fixed(self.size.height),
        )
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, self.size.width, self.size.height)
    }

    fn draw(
        &self,
        _: &Tree,
        renderer: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
        let bounds = layout.bounds();
        renderer.draw_image(
            image::Image::new(self.handle.clone())
                .filter_method(self.filter)
                .snap(true),
            bounds,
            bounds,
        );
    }
}

impl<'a, Message: 'a> From<ScreenImage> for Element<'a, Message> {
    fn from(screen: ScreenImage) -> Self {
        Element::new(screen)
    }
}
