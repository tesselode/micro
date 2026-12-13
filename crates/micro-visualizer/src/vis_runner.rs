mod chapters;
mod rendering;
mod ui;

use std::{io::Write, process::Child, time::Duration};

use kira::{
	sound::{
		streaming::{StreamingSoundData, StreamingSoundHandle},
		EndPosition, FromFileError, PlaybackPosition, PlaybackState, Region,
	},
	AudioManager, AudioManagerSettings, Decibels, Tween,
};
use micro::{
	graphics::{
		texture::{FilterMode, TextureSettings},
		Canvas, CanvasSettings,
	},
	input::Scancode,
	math::{UVec2, Vec2},
	App, Event, Micro,
};

use crate::{
	conversions::{frame_to_seconds, seconds_to_frames, seconds_to_frames_i64},
	Visualizer, VisualizerInfo,
};

const FINISHED_SEEK_DETECTION_THRESHOLD: Duration = Duration::from_millis(100);

pub struct VisRunner {
	visualizer: Box<dyn Visualizer>,
	audio_manager: AudioManager,
	mode: Mode,
	repeat_chapter: bool,
	num_frames: u64,
	previous_frame: u64,
	canvas: Canvas,
	live_resolution: LiveResolution,
	rendering_settings: RenderingSettings,
	show_rendering_window: bool,
	volume: Decibels,
}

impl VisRunner {
	pub fn new(micro: &mut Micro, visualizer: Box<dyn Visualizer>) -> Self {
		dotenvy::dotenv().ok();
		let audio_manager =
			AudioManager::new(AudioManagerSettings::default()).expect("error initializing audio");
		let sound_data = StreamingSoundData::from_file(visualizer.audio_path())
			.expect("error loading audio file");
		let num_frames =
			seconds_to_frames(sound_data.duration().as_secs_f64(), visualizer.frame_rate());
		let canvas = Canvas::new(micro, visualizer.video_resolution(), main_canvas_settings());
		let rendering_settings = if let Some(chapters) = visualizer.chapters() {
			RenderingSettings {
				start_chapter_index: 0,
				end_chapter_index: chapters.len() - 1,
			}
		} else {
			RenderingSettings::default()
		};
		VisRunner {
			visualizer,
			audio_manager,
			mode: Mode::Stopped {
				data: Some(sound_data),
				start_frame: 0,
			},
			repeat_chapter: false,
			num_frames,
			previous_frame: u64::MAX,
			canvas,
			live_resolution: LiveResolution::Full,
			rendering_settings,
			show_rendering_window: false,
			volume: Decibels::IDENTITY,
		}
	}

	fn playing(&self) -> bool {
		match &self.mode {
			Mode::Stopped { .. } => false,
			Mode::PlayingOrPaused { sound, .. } => sound.state() == PlaybackState::Playing,
			Mode::Rendering { .. } => false,
		}
	}

	fn current_frame(&self) -> u64 {
		match &self.mode {
			Mode::Stopped { start_frame, .. } => *start_frame,
			Mode::PlayingOrPaused {
				sound,
				in_progress_seek,
			} => in_progress_seek.unwrap_or_else(|| {
				seconds_to_frames(sound.position(), self.visualizer.frame_rate())
			}),
			Mode::Rendering { current_frame, .. } => *current_frame,
		}
	}

	fn play_or_resume(&mut self) {
		match &mut self.mode {
			Mode::Stopped { data, start_frame } => {
				let mut data = data.take().unwrap();
				data.settings.start_position = PlaybackPosition::Seconds(frame_to_seconds(
					*start_frame,
					self.visualizer.frame_rate(),
				));
				self.mode = Mode::PlayingOrPaused {
					sound: self
						.audio_manager
						.play(data.loop_region(self.audio_loop_region()))
						.expect("error playing sound"),
					in_progress_seek: None,
				};
			}
			Mode::PlayingOrPaused { sound, .. } => {
				sound.resume(Tween::default());
			}
			Mode::Rendering { .. } => unreachable!("not supported in rendering mode"),
		}
	}

	fn pause(&mut self) {
		if let Mode::PlayingOrPaused { sound, .. } = &mut self.mode {
			sound.pause(Tween::default());
		}
	}

	fn toggle_playback(&mut self) {
		if self.playing() {
			self.pause();
		} else {
			self.play_or_resume();
		}
	}

	fn seek(&mut self, frame: u64) {
		match &mut self.mode {
			Mode::Stopped { start_frame, .. } => {
				*start_frame = frame;
			}
			Mode::PlayingOrPaused {
				sound,
				in_progress_seek,
			} => {
				sound.seek_to(frame_to_seconds(frame, self.visualizer.frame_rate()));
				*in_progress_seek = Some(frame);
			}
			Mode::Rendering { .. } => unreachable!("not supported in rendering mode"),
		}
	}

	fn seek_by(&mut self, delta: i64) {
		let frame = (self.current_frame() as i64 + delta).clamp(0, self.num_frames as i64);
		self.seek(frame as u64)
	}

	fn seek_by_seconds(&mut self, delta: f64) {
		let delta_frames = seconds_to_frames_i64(delta, self.visualizer.frame_rate());
		self.seek_by(delta_frames)
	}

	fn vis_info(&self) -> VisualizerInfo {
		let current_frame = self.current_frame();
		let current_chapter_frame = self
			.visualizer
			.chapters()
			.and_then(|chapters| chapters.at_frame(current_frame))
			.map(|chapter| current_frame - chapter.start_frame);
		let current_chapter_time = current_chapter_frame.map(|frame| {
			Duration::from_secs_f64(frame_to_seconds(frame, self.visualizer.frame_rate()))
		});
		VisualizerInfo {
			resolution: self.current_resolution(),
			current_frame,
			current_time: Duration::from_secs_f64(frame_to_seconds(
				current_frame,
				self.visualizer.frame_rate(),
			)),
			current_chapter_index: self
				.visualizer
				.chapters()
				.and_then(|chapters| chapters.index_at_frame(current_frame)),
			current_chapter_frame,
			current_chapter_time,
			num_frames: self.num_frames,
		}
	}

	fn current_resolution(&self) -> UVec2 {
		if matches!(self.mode, Mode::Rendering { .. }) {
			self.visualizer.video_resolution()
		} else {
			self.visualizer.video_resolution() / self.live_resolution.as_divisor()
		}
	}

	fn audio_loop_region(&self) -> Option<Region> {
		if !self.repeat_chapter {
			return None;
		}
		if let Some(chapters) = self.visualizer.chapters() {
			let current_chapter_index = chapters
				.index_at_frame(self.current_frame())
				.expect("no current chapter");
			let current_chapter = &chapters[current_chapter_index];
			let start_frame = current_chapter.start_frame;
			let end_frame = chapters
				.end_frame(current_chapter_index)
				.unwrap_or(self.num_frames);
			Some(Region {
				start: PlaybackPosition::Seconds(frame_to_seconds(
					start_frame,
					self.visualizer.frame_rate(),
				)),
				end: EndPosition::Custom(PlaybackPosition::Seconds(frame_to_seconds(
					end_frame,
					self.visualizer.frame_rate(),
				))),
			})
		} else {
			Some(Region {
				start: PlaybackPosition::Seconds(0.0),
				end: EndPosition::EndOfAudio,
			})
		}
	}
}

impl App for VisRunner {
	fn debug_stats(&mut self, micro: &mut Micro) -> Option<Vec<String>> {
		Some(vec![format!("{:.0} FPS", micro.fps())])
	}

	fn debug_menu(&mut self, micro: &mut Micro, ui: &mut micro::egui::Ui) {
		self.render_main_menu_contents(micro, ui)
	}

	fn debug_ui(
		&mut self,
		micro: &mut Micro,
		egui_ctx: &micro::egui::Context,
		_ui: &mut micro::egui::Ui,
	) {
		self.render_rendering_window(micro, egui_ctx);
		self.visualizer.ui(micro, egui_ctx, self.vis_info());
	}

	fn event(&mut self, micro: &mut Micro, event: Event) {
		if let Event::KeyPressed { key, .. } = event {
			match key {
				Scancode::Space => self.toggle_playback(),
				Scancode::Left => self.seek_by_seconds(-10.0),
				Scancode::Right => self.seek_by_seconds(10.0),
				Scancode::Comma => self.go_to_previous_chapter(),
				Scancode::Period => self.go_to_next_chapter(),
				_ => {}
			}
		}

		self.visualizer.event(micro, self.vis_info(), event);
	}

	fn update(&mut self, micro: &mut Micro, delta_time: Duration) {
		let loop_region = self.audio_loop_region();

		if self.canvas.size() != self.current_resolution() {
			self.canvas = Canvas::new(micro, self.current_resolution(), main_canvas_settings());
		}

		if let Mode::PlayingOrPaused {
			sound,
			in_progress_seek,
		} = &mut self.mode
		{
			sound.set_volume(self.volume, Tween::default());
			sound.set_loop_region(loop_region);
			if let Some(in_progress_seek_destination) = in_progress_seek {
				let detection_threshold_frames = seconds_to_frames_i64(
					FINISHED_SEEK_DETECTION_THRESHOLD.as_secs_f64(),
					self.visualizer.frame_rate(),
				);
				let sound_position_frames =
					seconds_to_frames_i64(sound.position(), self.visualizer.frame_rate());
				if (sound_position_frames - *in_progress_seek_destination as i64).abs()
					<= detection_threshold_frames
				{
					*in_progress_seek = None;
				}
			}
			if sound.state() == PlaybackState::Stopped {
				self.mode = Mode::Stopped {
					data: Some(
						StreamingSoundData::from_file(self.visualizer.audio_path())
							.expect("error loading audio file"),
					),
					start_frame: 0,
				};
			}
		}

		self.visualizer.update(micro, self.vis_info(), delta_time);
	}

	fn draw(&mut self, micro: &mut Micro) {
		let current_frame = self.current_frame();
		if current_frame != self.previous_frame {
			self.visualizer.draw(micro, self.vis_info(), &self.canvas);
			self.previous_frame = current_frame;
		}
		let max_horizontal_scale = micro.window_size().x as f32 / self.canvas.size().x as f32;
		let max_vertical_scale = micro.window_size().y as f32 / self.canvas.size().y as f32;
		let scale = max_horizontal_scale.min(max_vertical_scale);
		self.canvas
			.translated_2d(-self.canvas.size().as_vec2() / 2.0)
			.scaled_2d(Vec2::splat(scale))
			.translated_2d(micro.window_size().as_vec2() / 2.0)
			.draw(micro);
	}

	fn post_draw(&mut self, micro: &mut Micro) {
		if let Mode::Rendering {
			end_frame,
			current_frame,
			ffmpeg_process,
		} = &mut self.mode
		{
			let mut should_stop_rendering = false;
			self.canvas.read(micro, |data| {
				let ffmpeg_stdin = ffmpeg_process.stdin.as_mut().unwrap();
				let write_result = ffmpeg_stdin.write_all(data);
				if write_result.is_err() {
					should_stop_rendering = true;
				} else {
					*current_frame += 1;
					if *current_frame > *end_frame {
						should_stop_rendering = true;
					}
				}
			});
			if should_stop_rendering {
				self.on_rendering_finished(micro);
			}
		}
	}
}

#[allow(clippy::large_enum_variant)]
enum Mode {
	Stopped {
		data: Option<StreamingSoundData<FromFileError>>,
		start_frame: u64,
	},
	PlayingOrPaused {
		sound: StreamingSoundHandle<FromFileError>,
		in_progress_seek: Option<u64>,
	},
	Rendering {
		end_frame: u64,
		current_frame: u64,
		ffmpeg_process: Child,
	},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LiveResolution {
	Full,
	Half,
	Quarter,
	Eighth,
}

impl LiveResolution {
	const NUM_RESOLUTIONS: usize = 4;

	fn as_divisor(self) -> u32 {
		match self {
			LiveResolution::Full => 1,
			LiveResolution::Half => 2,
			LiveResolution::Quarter => 4,
			LiveResolution::Eighth => 8,
		}
	}

	fn label(self) -> &'static str {
		match self {
			LiveResolution::Full => "Full",
			LiveResolution::Half => "Half",
			LiveResolution::Quarter => "Quarter",
			LiveResolution::Eighth => "Eighth",
		}
	}
}

impl From<usize> for LiveResolution {
	fn from(value: usize) -> Self {
		match value {
			0 => Self::Full,
			1 => Self::Half,
			2 => Self::Quarter,
			3 => Self::Eighth,
			_ => panic!("invalid LiveResolution"),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
struct RenderingSettings {
	start_chapter_index: usize,
	end_chapter_index: usize,
}

fn main_canvas_settings() -> CanvasSettings {
	CanvasSettings {
		readable: true,
		texture_settings: TextureSettings {
			minifying_filter: FilterMode::Linear,
			magnifying_filter: FilterMode::Linear,
			..Default::default()
		},
		..Default::default()
	}
}
