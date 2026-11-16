//! Concrete representation of a [Font][f] in the form of a sheet of glyph images.
//!
//! [FontSheet]s are one method of representing a sized and scaled [Font][f] in a concrete form,
//! allowing it to be rendered. [FontSheet]s are by nature limited to an explicit subsection of
//! character codes, however. If you need to represent a significantly large amount of Unicode, then
//! [FontSheet]s may not be a great way to do it.
//!
//! [f]: crate::render::font::Font

use async_trait::async_trait;
use std::sync::Arc;
use tracing::warn;
use vulkano::buffer::{Buffer, BufferContents, BufferCreateInfo, BufferUsage, Subbuffer};
use vulkano::command_buffer::{AutoCommandBufferBuilder, CommandBufferUsage, CopyBufferToImageInfo, PrimaryAutoCommandBuffer, PrimaryCommandBufferAbstract};
use vulkano::format::Format;
use vulkano::image::sampler::{Filter, Sampler, SamplerCreateInfo};
use vulkano::image::view::ImageView;
use vulkano::image::{Image, ImageCreateInfo, ImageType, ImageUsage};
use vulkano::memory::allocator::{AllocationCreateInfo, MemoryTypeFilter};
use vulkano::pipeline::graphics::GraphicsPipelineCreateInfo;
use vulkano::pipeline::graphics::color_blend::{AttachmentBlend, ColorBlendAttachmentState, ColorBlendState};
use vulkano::pipeline::graphics::input_assembly::InputAssemblyState;
use vulkano::pipeline::graphics::multisample::MultisampleState;
use vulkano::pipeline::graphics::rasterization::{CullMode, RasterizationState};
use vulkano::pipeline::graphics::vertex_input::{Vertex, VertexDefinition};
use vulkano::pipeline::layout::PipelineDescriptorSetLayoutCreateInfo;
use vulkano::pipeline::{Pipeline, PipelineBindPoint, PipelineLayout, PipelineShaderStageCreateInfo};
use vulkano::render_pass::Subpass;
use vulkano::sync::GpuFuture;
use vulkano::{DeviceSize, Validated};

use crate::event::Event;
use crate::render::descriptor_set::EngineDescriptorSet;
use crate::render::font::Font;
use crate::render::font::compositor::FontRenderer;
use crate::render::font::layout::PositionedChar;
use crate::render::font::size::FontSizer;
use crate::render::image::EngineImageViewSampler;
use crate::render::pipeline::{EngineGraphicsPipeline, VKGraphicsPipelineSource, ViewportType};
use crate::render::{EngineDevice, FlatVertex, RenderTarget, Renderer, RendererPostEvent, VulkanoError};
use crate::resource::manager::ResourceLoadContext;
use crate::resource::{Resource, ResourceLoadDataSet, ResourceLoadError, ResourceLoader, ResourceLoaderSourceType, ResourceMut};

/// Starting character code (inclusive) of the Unicode Latin chart
pub const UNICODE_LATIN_START: u32 = 0x20;
/// Ending character code (exclusive) of the Unicode Latin chart
pub const UNICODE_LATIN_END: u32 = 0x7F;

/// Mapping layer between character codes and [FontSheet] indices.
///
/// A [FontSheet] can only represent a subset of all possible character codes, so a [FontSheetMap]
/// serves to map between a given character code and the relevant index in the [FontSheet].
pub trait FontSheetMap: Send + Sync + 'static {
    /// Map a character code to a [FontSheet] index, or None if it doesn't exist in the [FontSheet].
    fn map_char_direct(&self, c: char) -> Option<u32>;
    /// The index to use as a replacement for all character codes that don't map; possibly None.
    fn replacement(&self) -> Option<u32>;
    /// The total count of indices possible to map to.
    fn count(&self) -> u32;
    /// Map a character code to a [FontSheet] index, or [FontSheetMap::replacement()] if it doesn't
    /// exist in the [FontSheet].
    fn map_char(&self, c: char) -> Option<u32> {
        self.map_char_direct(c).or(self.replacement())
    }
    /// All possible character codes that can map to an index.
    fn supported_chars(&self) -> Box<dyn Iterator<Item=char>>;
}

/// [FontSheetMap] for standard Unicode chart mapping.
///
/// Covers a finite sequential section of the Unicode space.
pub struct UnicodeFontSheetMap {
    char_start: u32,
    length: u32,
}

impl UnicodeFontSheetMap {
    /// Create a [UnicodeFontSheetMap] that covers `block_begin` to `block_end` indices in the
    /// Unicode space.
    #[inline]
    pub fn new(block_begin: u32, block_end: u32) -> Self {
        Self {
            char_start: block_begin,
            length: block_end - block_begin,
        }
    }

    /// A font sheet mapping that spans latin unicode \0020 (space) through \007E (~), which makes
    /// up the printable characters of the first unicode block "C0 Controls and Basic Latin".
    ///
    /// See also: https://www.unicode.org/charts/PDF/U0000.pdf
    #[inline]
    pub fn basic_latin() -> Self {
        Self::new(UNICODE_LATIN_START, UNICODE_LATIN_END)
    }
}

impl FontSheetMap for UnicodeFontSheetMap {
    fn map_char_direct(&self, c: char) -> Option<u32> {
        let c_idx = c as u32;
        if c_idx < self.char_start || c_idx >= (self.char_start + self.length) {
            None
        } else {
            Some(c_idx - self.char_start)
        }
    }

    fn replacement(&self) -> Option<u32> {
        Some(self.length)
    }

    fn count(&self) -> u32 {
        // +1 for the replacement char
        self.length + 1
    }

    fn supported_chars(&self) -> Box<dyn Iterator<Item=char>> {
        Box::new(
            (self.char_start..(self.char_start + self.length))
                .map(|char_idx| char::from_u32(char_idx).unwrap())
                .chain([char::REPLACEMENT_CHARACTER].into_iter())
        )
    }
}

/// Pre-sized sheet of images representing an explicit subsection of a [Font][f].
///
/// [FontSheet]s are usually comprised of the following:
///  * Sheet of actual images
///  * [FontSheetMap] used to map character codes to image indices
///  * [FontSizer] used to size and position rendered text using this [FontSheet]
///
/// [f]: crate::render::font::Font
pub struct FontSheet {
    font: Arc<Resource<dyn Font>>,
    sheet: Arc<ImageView>,
    mapper: Arc<dyn FontSheetMap>,
    sizer: Arc<dyn FontSizer>,
}

impl FontSheet {
    /// Create a new [FontSheet].
    ///
    /// It is recommended to create font sheets via the [Resource] system, using [Self::from_font()]
    /// instead.
    #[inline]
    pub fn new(
        font: Arc<Resource<dyn Font>>,
        sheet: Arc<ImageView>,
        mapper: Arc<dyn FontSheetMap>,
        sizer: Arc<dyn FontSizer>,
    ) -> Self {
        Self {
            font,
            sheet,
            mapper,
            sizer,
        }
    }

    /// The [Font] used to create this [FontSheet].
    pub fn font(&self) -> &Arc<Resource<dyn Font>> {
        &self.font
    }

    /// A Vulkan ImageView for the array of glyph images this [FontSheet] represents.
    #[inline]
    pub fn image_view(&self) -> &Arc<ImageView> { &self.sheet }

    /// [FontSheetMap] for this [FontSheet].
    #[inline]
    pub fn mapper(&self) -> &Arc<dyn FontSheetMap> { &self.mapper }

    /// [FontSizer] for this [FontSheet].
    #[inline]
    pub fn sizer(&self) -> &Arc<dyn FontSizer> { &self.sizer }
}

/// [ResourceLoader] for a [FontSheet].
///
/// This loader will sub-load a [Font] and define the relevant dependency.
///
/// Resource updating will be synced with a provided [Renderer], so that updates only occur between
/// render passes.
pub struct FontSheetLoader<L> {
    font_loader: L,
    renderer: Arc<Renderer>,
    px_scale: f32,
    mapper: Arc<dyn FontSheetMap>,
}

impl<L> FontSheetLoader<L> {
    /// Create a new [FontSheetLoader].
    pub fn new(
        font_loader: L,
        renderer: Arc<Renderer>,
        px_scale: f32,
        mapper: Arc<dyn FontSheetMap>,
    ) -> Self {
        Self {
            font_loader,
            renderer,
            px_scale,
            mapper,
        }
    }

    // Encapsulated in separate function to hide AutoCommandBufferBuilder from the async context,
    // because for SOME reason it thinks it gets used across an await boundary - wut.
    fn build_upload_buffer(
        device: &Arc<EngineDevice>,
        upload_buffer: Subbuffer<[u8]>,
        image: Arc<Image>,
    ) -> Result<Arc<PrimaryAutoCommandBuffer>, ResourceLoadError> {
        let mut uploads = AutoCommandBufferBuilder::primary(
            device.command_buffer_allocator().as_ref(),
            device.queue().queue_family_index(),
            CommandBufferUsage::OneTimeSubmit,
        ).map_err(Validated::unwrap).map_err(ResourceLoadError::from_error)?;

        uploads.copy_buffer_to_image(CopyBufferToImageInfo::buffer_image(
            upload_buffer,
            image.clone(),
        )).map_err(ResourceLoadError::from_error)?;

        uploads
            .build()
            .map_err(Validated::unwrap).map_err(ResourceLoadError::from_error)
    }
}

#[async_trait]
impl<L> ResourceLoader for FontSheetLoader<L>
where
    L: ResourceLoader<Output = dyn Font> + Clone,
{
    type Output = FontSheet;
    type Key = L::Key;

    async fn load(&self, _: ResourceLoadDataSet, ctx: &ResourceLoadContext) -> Result<Box<Self::Output>, ResourceLoadError> {
        let font = ctx.get_with_loader(
            ctx.key().id(),
            self.font_loader.clone(),
        ).await?;

        let char_img_data = font.read().char_img_data(self.px_scale, self.mapper.as_ref());
        let img_size = char_img_data.img_size();
        let img_byte_size = char_img_data.img_byte_size();
        let sizer = char_img_data.sizer();

        let image = Image::new(
            self.renderer.device().memory_allocator().clone(),
            ImageCreateInfo {
                image_type: ImageType::Dim2d,
                format: Format::R8G8B8A8_SRGB,
                extent: [img_size.x, img_size.y, 1],
                array_layers: char_img_data.len() as u32,
                usage: ImageUsage::TRANSFER_DST | ImageUsage::SAMPLED,
                ..Default::default()
            },
            AllocationCreateInfo::default(),
        ).map_err(Validated::unwrap).map_err(ResourceLoadError::from_error)?;

        let upload_buffer = Buffer::new_slice(
            self.renderer.device().memory_allocator().clone(),
            BufferCreateInfo {
                usage: BufferUsage::TRANSFER_SRC,
                ..Default::default()
            },
            AllocationCreateInfo {
                memory_type_filter: MemoryTypeFilter::PREFER_HOST
                    | MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
                ..Default::default()
            },
            (img_byte_size * char_img_data.len()) as DeviceSize,
        ).map_err(Validated::unwrap).map_err(ResourceLoadError::from_error)?;

        for (idx, glyph) in char_img_data.enumerate() {
            let start_idx = idx * img_byte_size;
            let end_idx = (idx + 1) * img_byte_size;
            upload_buffer.write()
                .map_err(ResourceLoadError::from_error)?
                [start_idx..end_idx]
                .copy_from_slice(&glyph);
        }

        let cmd_buffer = Self::build_upload_buffer(
            self.renderer.device(),
            upload_buffer,
            image.clone(),
        )?;

        cmd_buffer
            .execute(self.renderer.device().queue().clone())
            .map_err(ResourceLoadError::from_error)?
            .then_signal_fence_and_flush()
            .map_err(Validated::unwrap).map_err(ResourceLoadError::from_error)?
            .await
            .map_err(ResourceLoadError::from_error)?;

        let image_view = ImageView::new_default(image)
            .map_err(Validated::unwrap).map_err(ResourceLoadError::from_error)?;

        Ok(Box::new(FontSheet::new(
            font,
            image_view,
            self.mapper.clone(),
            sizer,
        )))
    }

    async fn update(&self, resource: ResourceMut<Self::Output>, new_value: Box<Self::Output>) {
        let key = resource.resource().key().to_box();
        let result = self.renderer.event_bus().register_once(move |_event: &mut Event<RendererPostEvent>| {
            resource.replace(new_value);
        }).unwrap().await;
        if let Err(_) = result {
            warn!(?key, "Event bus closed; resource will never update");
        }
    }

    #[inline(always)]
    fn key(&self) -> Self::Key {
        self.font_loader.key()
    }

    #[inline(always)]
    fn source_type(&self) -> ResourceLoaderSourceType {
        ResourceLoaderSourceType::Virtual
    }
}

#[derive(BufferContents, Vertex)]
#[repr(C)]
struct GlyphInstance {
    #[format(R32_SFLOAT)]
    index: f32,
    #[format(R32G32_SFLOAT)]
    offset: [f32; 2],
    #[format(R32G32_SFLOAT)]
    scale: [f32; 2],
    #[format(R32G32B32_SFLOAT)]
    color: [f32; 3],
}

mod text_vert {
    vulkano_shaders::shader! {
        ty: "vertex",
        path: "src/render/font/shaders/sheet.vert",
    }
}

mod text_frag {
    vulkano_shaders::shader! {
        ty: "fragment",
        path: "src/render/font/shaders/sheet.frag",
    }
}

/// [FontRenderer] for [FontSheet].
pub struct FontSheetRenderer {
    target: Arc<dyn RenderTarget>,
    device: Arc<EngineDevice>,
    font_sheet: Arc<Resource<FontSheet>>,
    graphics: Arc<EngineGraphicsPipeline>,
    glyph_buffer: Subbuffer<[FlatVertex]>,
    descriptor_set: EngineDescriptorSet,
}

impl FontSheetRenderer {
    /// Create a [FontSheetRenderer] from a [FontSheet].
    pub fn new(renderer: &Arc<Renderer>, subpass: &Subpass, font_sheet: Arc<Resource<FontSheet>>) -> Box<dyn FontRenderer> {
        let text_vert = text_vert::load(renderer.device().vk_device().clone())
            .expect("Failed to create vertex shader module")
            .entry_point("main").unwrap();

        let text_frag = text_frag::load(renderer.device().vk_device().clone())
            .expect("Failed to create fragment shader module")
            .entry_point("main").unwrap();

        let vertex_input_state = Some([FlatVertex::per_vertex(), GlyphInstance::per_instance()]
            .definition(&text_vert.info().input_interface)
            .unwrap()
        );

        let stages = [
            PipelineShaderStageCreateInfo::new(text_vert),
            PipelineShaderStageCreateInfo::new(text_frag),
        ];

        let layout = PipelineLayout::new(
            renderer.device().vk_device().clone(),
            PipelineDescriptorSetLayoutCreateInfo::from_stages(&stages)
                .into_pipeline_layout_create_info(renderer.device().vk_device().clone())
                .unwrap(),
        ).unwrap();
        let descriptor_layout = layout.set_layouts().get(0).unwrap().clone();

        let create_info = GraphicsPipelineCreateInfo {
            stages: stages.into_iter().collect(),
            vertex_input_state,
            subpass: Some(subpass.clone().into()),
            color_blend_state: Some(ColorBlendState::with_attachment_states(
                subpass.num_color_attachments(),
                ColorBlendAttachmentState {
                    blend: Some(AttachmentBlend::alpha()),
                    ..Default::default()
                },
            )),
            input_assembly_state: Some(InputAssemblyState::default()),
            rasterization_state: Some(RasterizationState {
                cull_mode: CullMode::Back,
                ..Default::default()
            }),
            multisample_state: Some(MultisampleState::default()),
            ..GraphicsPipelineCreateInfo::layout(layout)
        };

        let graphics = EngineGraphicsPipeline::new(
            renderer,
            create_info,
            ViewportType::TopLeft,
        );

        let font_sampler = Arc::new(EngineImageViewSampler::new(
            font_sheet.read().image_view().clone(),
            Sampler::new(
                renderer.device().vk_device().clone(),
                SamplerCreateInfo {
                    mag_filter: Filter::Linear,
                    min_filter: Filter::Linear,
                    ..Default::default()
                }
            ).unwrap(),
        ));
        let update_font_sampler = font_sampler.clone();
        font_sheet.attach_update_callback_blocking(move |font_sheet: Arc<Resource<FontSheet>>| {
            let update_font_sampler = update_font_sampler.clone();
            async move {
                update_font_sampler.set_image_view(font_sheet.read().image_view().clone());
            }
        });

        let glyph_buffer = FlatVertex::buffer(
            renderer.device().memory_allocator().clone(),
            glm::vec2(0.0, 0.0),
            glm::vec2(1.0, 1.0),
        );

        let descriptor_set = EngineDescriptorSet::builder(renderer.clone())
            .layout(descriptor_layout)
            .descriptor_source(0, font_sampler)
            .build();

        Box::new(Self {
            target: renderer.target().clone(),
            device: renderer.device().clone(),
            font_sheet,
            graphics,
            glyph_buffer,
            descriptor_set,
        })
    }
}

impl FontRenderer for FontSheetRenderer {
    fn build_commands(
        &self,
        builder: &mut AutoCommandBufferBuilder<PrimaryAutoCommandBuffer>,
        buffer: Vec<PositionedChar>,
    ) -> Result<(), VulkanoError> {
        let graphics = self.graphics.vk_graphics();

        let font_sheet = self.font_sheet.read();
        let mapper = font_sheet.mapper();
        let sizer = font_sheet.sizer();
        let screen_size = self.target.extent();
        let screen_scale = glm::vec2(
            // 2.0 because Vulkan screen coords go from -1.0 to 1.0
            2.0 / screen_size.x as f32,
            2.0 / screen_size.y as f32,
        );

        let glyphs = buffer.into_iter()
            .filter_map(|layout_char| {
                if let Some(index) = mapper.map_char(layout_char.value) {
                    Some(GlyphInstance {
                        index: index as f32,
                        offset: [
                            layout_char.position.x * screen_scale.x - 1.0,
                            layout_char.position.y * screen_scale.y - 1.0,
                        ],
                        scale: [
                            sizer.width(layout_char.size) * screen_scale.x,
                            sizer.height(layout_char.size) * screen_scale.y,
                        ],
                        color: layout_char.color.into(),
                    })
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        if glyphs.is_empty() {
            // Nothing to render, we're done here
            return Ok(());
        }

        // TODO: Reuse the buffer somehow?
        let instance_buffer = Buffer::from_iter(
            self.device.memory_allocator().clone(),
            BufferCreateInfo {
                usage: BufferUsage::VERTEX_BUFFER,
                ..Default::default()
            },
            AllocationCreateInfo {
                memory_type_filter: MemoryTypeFilter::PREFER_DEVICE
                    | MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
                ..Default::default()
            },
            glyphs,
        ).map_err(Validated::unwrap)?;
        let instance_buffer_len = instance_buffer.len() as u32;

        builder
            .bind_pipeline_graphics(graphics.clone()).unwrap()
            .bind_descriptor_sets(
                PipelineBindPoint::Graphics,
                graphics.layout().clone(),
                0,
                self.descriptor_set.descriptor_set().map_err(Validated::unwrap)?,
            ).unwrap()
            .bind_vertex_buffers(0, (
                self.glyph_buffer.clone(),
                instance_buffer,
            )).unwrap()
            .draw(
                self.glyph_buffer.len() as u32,
                instance_buffer_len,
                0,
                0,
            ).unwrap();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unicode_map_basic_latin() {
        let basic_latin_chars = format!(
            "{}{}{}",
            " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ",
            "[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~",
            char::REPLACEMENT_CHARACTER,
        );
        let basic_latin_char_count = basic_latin_chars.chars().count();

        let mapper = UnicodeFontSheetMap::basic_latin();

        assert_eq!(mapper.supported_chars().collect::<String>(), basic_latin_chars);
        assert_eq!(mapper.count() as usize, basic_latin_char_count);
        assert_eq!(mapper.replacement(), Some((basic_latin_char_count - 1) as u32));
    }
}