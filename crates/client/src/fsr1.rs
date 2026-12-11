//! FSR1 EASU spatial upscaling post-process (gated AA mode, see
//! docs/FSR_SPIKE.md). Structure forked/trimmed from Bevy 0.20's built-in
//! effect-stack plugin (`bevy_post_process::effect_stack`, MIT/Apache):
//! one component, one fullscreen pass before tonemapping, fed by
//! `MainPassResolutionOverride` (renders the main pass at `scale` of
//! display res). Shader: AMD FidelityFX-FSR 1.0 EASU, MIT (fsr1_post.wesl).

use bevy::asset::{AssetServer, Handle, embedded_asset, load_embedded_asset};
use bevy::core_pipeline::FullscreenShader;
use bevy::core_pipeline::schedule::{Core3d, Core3dSystems};
use bevy::core_pipeline::tonemapping::tonemapping;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::query::QueryItem;
use bevy::ecs::reflect::ReflectComponent;
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::ecs::system::lifetimeless::Read;
use bevy::post_process::bloom::bloom;
use bevy::prelude::*;
use bevy::reflect::std_traits::ReflectDefault;
use bevy::render::camera::ExtractedCamera;
use bevy::render::diagnostic::RecordDiagnostics;
use bevy::render::extract_component::{ExtractComponent, ExtractComponentPlugin};
use bevy::render::render_resource::{
    BindGroupEntries, BindGroupLayoutDescriptor, BindGroupLayoutEntries, CachedRenderPipelineId,
    ColorTargetState, ColorWrites, DynamicUniformBuffer, FilterMode, FragmentState,
    MipmapFilterMode, Operations, PipelineCache, RenderPassColorAttachment, RenderPassDescriptor,
    RenderPipelineDescriptor, Sampler, SamplerBindingType, SamplerDescriptor, ShaderStages,
    SpecializedRenderPipeline, SpecializedRenderPipelines, TextureFormat, TextureSampleType,
    binding_types::{sampler, texture_2d, uniform_buffer},
};
use bevy::render::renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery};
use bevy::render::sync_component::SyncComponent;
use bevy::render::view::{ExtractedView, ViewTarget};
use bevy::render::{GpuResourceAppExt, Render, RenderApp, RenderStartup, RenderSystems};
use bevy::shader::Shader;
use bevy::utils::prelude::default;

/// AMD FSR1 EASU upscaling. `scale` = input/output resolution ratio
/// (render at `scale` via MainPassResolutionOverride, upscale here).
/// Inserted by the render preset system only in AaMode::Fsr1.
#[derive(Reflect, Component, Clone)]
#[reflect(Component, Default, Clone)]
pub struct Fsr1Easu {
    pub scale: f32,
}

impl Default for Fsr1Easu {
    fn default() -> Self {
        Self { scale: 0.7 }
    }
}

impl SyncComponent<RenderApp> for Fsr1Easu {
    type Target = Self;
}

impl ExtractComponent<RenderApp> for Fsr1Easu {
    type QueryData = Read<Fsr1Easu>;
    type QueryFilter = With<Camera>;
    type Out = Self;

    fn extract_component(item: QueryItem<'_, '_, Self::QueryData>) -> Option<Self::Out> {
        if item.scale > 0.05 && item.scale <= 1.0 {
            Some(item.clone())
        } else {
            None
        }
    }
}

#[derive(bevy::render::render_resource::ShaderType, Default)]
pub struct Fsr1Uniform {
    pub scale: f32,
    pub _pad0: f32,
    pub _pad1: f32,
    pub _pad2: f32,
}

#[derive(Resource)]
struct Fsr1Pipeline {
    bind_group_layout: BindGroupLayoutDescriptor,
    common_sampler: Sampler,
    fullscreen_shader: FullscreenShader,
    fragment_shader: Handle<Shader>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Fsr1PipelineKey {
    target_format: TextureFormat,
}

#[derive(Component, Deref, DerefMut)]
struct Fsr1PipelineId(CachedRenderPipelineId);

#[derive(Resource, Default)]
struct Fsr1UniformBuffers {
    fsr1: DynamicUniformBuffer<Fsr1Uniform>,
}

#[derive(Component)]
struct Fsr1UniformOffset(u32);

#[derive(Default)]
pub struct Fsr1Plugin;

impl Plugin for Fsr1Plugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "fsr1_post.wesl");
        app.add_plugins(ExtractComponentPlugin::<Fsr1Easu>::default());
        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };
        render_app
            .init_gpu_resource::<SpecializedRenderPipelines<Fsr1Pipeline>>()
            .init_gpu_resource::<Fsr1UniformBuffers>()
            .add_systems(RenderStartup, init_pipeline)
            .add_systems(
                Render,
                (prepare_pipelines, prepare_uniforms).in_set(RenderSystems::Prepare),
            )
            .add_systems(
                Core3d,
                fsr1_post
                    .in_set(Core3dSystems::PostProcess)
                    .after(bloom)
                    .before(tonemapping),
            );
    }
}

fn init_pipeline(
    mut commands: Commands,
    render_device: Res<RenderDevice>,
    fullscreen_shader: Res<FullscreenShader>,
    asset_server: Res<AssetServer>,
) {
    let bind_group_layout = BindGroupLayoutDescriptor::new(
        "fsr1 bind group layout",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (
                texture_2d(TextureSampleType::Float { filterable: true }),
                sampler(SamplerBindingType::Filtering),
                uniform_buffer::<Fsr1Uniform>(true),
            ),
        ),
    );
    let common_sampler = render_device.create_sampler(&SamplerDescriptor {
        mipmap_filter: MipmapFilterMode::Linear,
        min_filter: FilterMode::Linear,
        mag_filter: FilterMode::Linear,
        ..default()
    });
    commands.insert_resource(Fsr1Pipeline {
        bind_group_layout,
        common_sampler,
        fullscreen_shader: fullscreen_shader.clone(),
        fragment_shader: load_embedded_asset!(asset_server.as_ref(), "fsr1_post.wesl"),
    });
}

impl SpecializedRenderPipeline for Fsr1Pipeline {
    type Key = Fsr1PipelineKey;

    fn specialize(&self, key: Self::Key) -> RenderPipelineDescriptor {
        RenderPipelineDescriptor {
            label: Some("fsr1 easu".into()),
            layout: vec![self.bind_group_layout.clone()],
            vertex: self.fullscreen_shader.to_vertex_state(),
            fragment: Some(FragmentState {
                shader: self.fragment_shader.clone(),
                targets: vec![Some(ColorTargetState {
                    format: key.target_format,
                    blend: None,
                    write_mask: ColorWrites::ALL,
                })],
                ..default()
            }),
            ..default()
        }
    }
}

#[allow(clippy::type_complexity)] // Bevy system Query tuple (ECS-injected params)
fn prepare_pipelines(
    mut commands: Commands,
    pipeline_cache: Res<PipelineCache>,
    mut pipelines: ResMut<SpecializedRenderPipelines<Fsr1Pipeline>>,
    pipeline: Res<Fsr1Pipeline>,
    cameras: Query<(Entity, &ExtractedView), Or<(With<Fsr1Easu>, With<ExtractedCamera>)>>,
) {
    for (entity, view) in cameras.iter() {
        let pipeline_id = pipelines.specialize(
            &pipeline_cache,
            &pipeline,
            Fsr1PipelineKey {
                target_format: view.target_format,
            },
        );
        commands.entity(entity).insert(Fsr1PipelineId(pipeline_id));
    }
}

fn prepare_uniforms(
    mut commands: Commands,
    mut buffers: ResMut<Fsr1UniformBuffers>,
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    mut views: Query<(Entity, &Fsr1Easu), With<Fsr1Easu>>,
) {
    buffers.fsr1.clear();
    for (view_entity, fsr1) in views.iter_mut() {
        let offset = buffers.fsr1.push(&Fsr1Uniform {
            scale: fsr1.scale,
            ..default()
        });
        commands
            .entity(view_entity)
            .insert(Fsr1UniformOffset(offset));
    }
    buffers.fsr1.write_buffer(&render_device, &render_queue);
}

fn fsr1_post(
    view: ViewQuery<(&ViewTarget, &Fsr1PipelineId, &Fsr1Easu, &Fsr1UniformOffset)>,
    pipeline_cache: Res<PipelineCache>,
    pipeline: Res<Fsr1Pipeline>,
    buffers: Res<Fsr1UniformBuffers>,
    mut ctx: RenderContext,
) {
    let (view_target, pipeline_id, _fsr1, offset) = view.into_inner();
    let Some(render_pipeline) = pipeline_cache.get_render_pipeline(**pipeline_id) else {
        return;
    };
    let Some(binding) = buffers.fsr1.binding() else {
        return;
    };
    let post_process = view_target.post_process_write();
    let pass_descriptor = RenderPassDescriptor {
        label: Some("fsr1 easu"),
        color_attachments: &[Some(RenderPassColorAttachment {
            view: post_process.destination,
            depth_slice: None,
            resolve_target: None,
            ops: Operations::default(),
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    };
    let bind_group = ctx.render_device().create_bind_group(
        Some("fsr1 bind group"),
        &pipeline_cache.get_bind_group_layout(&pipeline.bind_group_layout),
        &BindGroupEntries::sequential((post_process.source, &pipeline.common_sampler, binding)),
    );
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let mut render_pass = ctx.begin_tracked_render_pass(pass_descriptor);
    let pass_span = diagnostics.pass_span(&mut render_pass, "fsr1 easu");
    render_pass.set_render_pipeline(render_pipeline);
    render_pass.set_bind_group(0, &bind_group, &[offset.0]);
    render_pass.draw(0..3, 0..1);
    pass_span.end(&mut render_pass);
}
