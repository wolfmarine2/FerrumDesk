use serde::{Deserialize, Serialize};

/// Protocol magic bytes for FDP v1 framing.
pub const FDP_MAGIC: [u8; 4] = *b"FDP1";

/// Current FDP protocol major version.
pub const FDP_VERSION_MAJOR: u16 = 1;

/// Current FDP protocol minor version.
pub const FDP_VERSION_MINOR: u16 = 1;

/// Fixed 12-byte wire frame header size.
pub const FDP_HEADER_LEN: usize = 12;

/// Maximum permitted single frame payload size (32 MiB).
pub const FDP_MAX_PAYLOAD_LEN: usize = 32 * 1024 * 1024;

/// Default tile edge dimension in pixels (64x64).
pub const DEFAULT_TILE_SIZE: u16 = 64;

/// Logical channel identifiers carried in the 12-byte wire header.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChannelId {
    Control = 0,
    Video = 1,
    Input = 2,
    Clipboard = 3,
    Cursor = 4,
    /// Reserved for future Opus/PCM audio streaming.
    Audio = 5,
    /// Reserved for future drag-and-drop / file transfer extensions.
    FileTransfer = 6,
}

impl ChannelId {
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            0 => Some(Self::Control),
            1 => Some(Self::Video),
            2 => Some(Self::Input),
            3 => Some(Self::Clipboard),
            4 => Some(Self::Cursor),
            5 => Some(Self::Audio),
            6 => Some(Self::FileTransfer),
            _ => None,
        }
    }
}

/// Wire message type discriminant.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageType {
    ClientHello = 0x01,
    ServerHello = 0x02,
    AuthChallenge = 0x03,
    AuthResponse = 0x04,
    AuthResult = 0x05,
    DisplayTopology = 0x10,
    SelectDisplay = 0x11,
    ResizeRequest = 0x12,
    QualityHint = 0x13,
    FrameUpdate = 0x20,
    FrameAck = 0x21,
    CursorUpdate = 0x22,
    /// One complete H.264 Annex-B access unit (never an independently coded tile).
    VideoFrame = 0x23,
    PointerMove = 0x30,
    PointerButton = 0x31,
    PointerScroll = 0x32,
    KeyEvent = 0x33,
    TextInput = 0x34,
    ClipboardUpdate = 0x40,
    Ping = 0x50,
    Pong = 0x51,
    ServerStats = 0x52,
    ErrorNotice = 0x7E,
    Disconnect = 0x7F,
}

impl MessageType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::ClientHello),
            0x02 => Some(Self::ServerHello),
            0x03 => Some(Self::AuthChallenge),
            0x04 => Some(Self::AuthResponse),
            0x05 => Some(Self::AuthResult),
            0x10 => Some(Self::DisplayTopology),
            0x11 => Some(Self::SelectDisplay),
            0x12 => Some(Self::ResizeRequest),
            0x13 => Some(Self::QualityHint),
            0x20 => Some(Self::FrameUpdate),
            0x21 => Some(Self::FrameAck),
            0x22 => Some(Self::CursorUpdate),
            0x23 => Some(Self::VideoFrame),
            0x30 => Some(Self::PointerMove),
            0x31 => Some(Self::PointerButton),
            0x32 => Some(Self::PointerScroll),
            0x33 => Some(Self::KeyEvent),
            0x34 => Some(Self::TextInput),
            0x40 => Some(Self::ClipboardUpdate),
            0x50 => Some(Self::Ping),
            0x51 => Some(Self::Pong),
            0x52 => Some(Self::ServerStats),
            0x7E => Some(Self::ErrorNotice),
            0x7F => Some(Self::Disconnect),
            _ => None,
        }
    }

    pub fn channel(self) -> ChannelId {
        match self {
            Self::ClientHello
            | Self::ServerHello
            | Self::AuthChallenge
            | Self::AuthResponse
            | Self::AuthResult
            | Self::DisplayTopology
            | Self::SelectDisplay
            | Self::ResizeRequest
            | Self::QualityHint
            | Self::Ping
            | Self::Pong
            | Self::ServerStats
            | Self::ErrorNotice
            | Self::Disconnect => ChannelId::Control,
            Self::FrameUpdate | Self::FrameAck | Self::VideoFrame => ChannelId::Video,
            Self::CursorUpdate => ChannelId::Cursor,
            Self::PointerMove
            | Self::PointerButton
            | Self::PointerScroll
            | Self::KeyEvent
            | Self::TextInput => ChannelId::Input,
            Self::ClipboardUpdate => ChannelId::Clipboard,
        }
    }
}

/// Wire frame header flags.
pub mod frame_flags {
    pub const NONE: u8 = 0x00;
    pub const KEYFRAME: u8 = 0x01;
    pub const URGENT: u8 = 0x02;
}

/// Feature capability flags exchanged during handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Capabilities(pub u64);

impl Capabilities {
    pub const MULTI_MONITOR: u64 = 1 << 0;
    pub const DYNAMIC_RESIZE: u64 = 1 << 1;
    pub const CURSOR_SHAPE: u64 = 1 << 2;
    pub const CLIPBOARD_TEXT: u64 = 1 << 3;
    pub const CLIPBOARD_IMAGE: u64 = 1 << 4;
    pub const FRAME_ACK_PACING: u64 = 1 << 5;
    pub const DAMAGE_RECTS: u64 = 1 << 6;
    pub const AUTH_CHALLENGE: u64 = 1 << 7;
    pub const KEYSYM_INPUT: u64 = 1 << 8;
    pub const SCANCODE_INPUT: u64 = 1 << 9;
    pub const TEXT_INPUT_IME: u64 = 1 << 10;
    pub const SMOOTH_SCROLL: u64 = 1 << 11;
    pub const VIRTUAL_DISPLAY: u64 = 1 << 12;
    /// Client and server support whole-frame H.264 Annex-B video (`VideoFrame`).
    /// Merely advertising `CodecId::H264` is insufficient: the new message is required.
    pub const VIDEO_STREAM_H264: u64 = 1 << 13;

    pub const fn all_standard() -> Self {
        Self(
            Self::MULTI_MONITOR
                | Self::DYNAMIC_RESIZE
                | Self::CURSOR_SHAPE
                | Self::CLIPBOARD_TEXT
                | Self::FRAME_ACK_PACING
                | Self::DAMAGE_RECTS
                | Self::AUTH_CHALLENGE
                | Self::KEYSYM_INPUT
                | Self::SCANCODE_INPUT
                | Self::TEXT_INPUT_IME
                | Self::SMOOTH_SCROLL
                | Self::VIDEO_STREAM_H264,
        )
    }

    pub const fn contains(self, flag: u64) -> bool {
        (self.0 & flag) == flag
    }

    pub const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn with(self, flag: u64) -> Self {
        Self(self.0 | flag)
    }
}

/// Tile and video codec identifiers.
///
/// IDs 0..=15 are tile-based pure-Rust codecs implemented today.
/// IDs 16..=31 are reserved extension slots for future hardware/software video codecs
/// (H.264, VP8, AV1, HEVC) without breaking FDP v1 wire compatibility.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CodecId {
    /// Uncompressed BGRA8888 pixels.
    Raw = 0,
    /// Single 4-byte BGRA solid color fill (massive savings on blank/terminal areas).
    SolidFill = 1,
    /// Pure-Rust QOI lossless compression (ideal for crisp UI widgets and code text).
    Qoi = 2,
    /// Pure-Rust LZ4 frame compression on BGRA pixels (ultra-low latency).
    Lz4 = 3,
    /// Zstd compression on BGRA pixels (high compression ratio over WAN/SSH).
    Zstd = 4,
    /// Pure-Rust adaptive-quality JPEG (ideal for wallpapers, photos, and video frames).
    Jpeg = 5,
    /// Reserved extension slot: H.264 Annex-B NAL stream.
    H264 = 16,
    /// Reserved extension slot: VP8 video frame.
    Vp8 = 17,
    /// Reserved extension slot: AV1 OBU frame.
    Av1 = 18,
    /// Reserved extension slot: HEVC / H.265 NAL stream.
    Hevc = 19,
}

impl CodecId {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Raw),
            1 => Some(Self::SolidFill),
            2 => Some(Self::Qoi),
            3 => Some(Self::Lz4),
            4 => Some(Self::Zstd),
            5 => Some(Self::Jpeg),
            16 => Some(Self::H264),
            17 => Some(Self::Vp8),
            18 => Some(Self::Av1),
            19 => Some(Self::Hevc),
            _ => None,
        }
    }

    /// Standard ordered list of pure-Rust zero-external-dependency codecs supported by default.
    pub fn default_pure_rust() -> Vec<Self> {
        vec![
            Self::SolidFill,
            Self::Qoi,
            Self::Lz4,
            Self::Zstd,
            Self::Jpeg,
            Self::Raw,
            Self::H264,
        ]
    }

    pub fn is_video_stream_reserved(self) -> bool {
        matches!(self, Self::H264 | Self::Vp8 | Self::Av1 | Self::Hevc)
    }
}

/// Pixel memory layout of raw buffers.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra8888 = 0,
    Rgba8888 = 1,
    Bgrx8888 = 2,
    Rgbx8888 = 3,
}

impl PixelFormat {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Bgra8888),
            1 => Some(Self::Rgba8888),
            2 => Some(Self::Bgrx8888),
            3 => Some(Self::Rgbx8888),
            _ => None,
        }
    }
}

/// Description of one physical or virtual monitor on the Linux host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
    /// Display scale factor multiplied by 1000 (1000 = 1.0x, 2000 = 2.0x HiDPI).
    pub scale_millifactor: u32,
    /// Refresh rate in millihertz (60000 = 60.000 Hz).
    pub refresh_mhz: u32,
    pub is_primary: bool,
}

/// Client handshake sent immediately upon connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub client_name: String,
    pub supported_codecs: Vec<CodecId>,
    pub capabilities: Capabilities,
    pub preferred_fps: u16,
    /// Adaptive lossy quality target (1..=100; 100 favors lossless).
    pub preferred_quality: u8,
    pub tile_size: u16,
    /// Optional requested initial virtual display width (0 = server native).
    pub initial_width: u16,
    /// Optional requested initial virtual display height (0 = server native).
    pub initial_height: u16,
}

impl Default for ClientHello {
    fn default() -> Self {
        Self {
            protocol_major: FDP_VERSION_MAJOR,
            protocol_minor: FDP_VERSION_MINOR,
            client_name: format!("fdp-client/{}", env!("CARGO_PKG_VERSION")),
            supported_codecs: CodecId::default_pure_rust(),
            capabilities: Capabilities::all_standard(),
            preferred_fps: 30,
            preferred_quality: 82,
            tile_size: DEFAULT_TILE_SIZE,
            initial_width: 0,
            initial_height: 0,
        }
    }
}

/// Server handshake acknowledging negotiated parameters and active monitors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHello {
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub server_name: String,
    pub backend_name: String,
    pub desktop_env: String,
    pub display_server: String,
    pub hostname: String,
    pub os_pretty_name: String,
    pub negotiated_codecs: Vec<CodecId>,
    pub negotiated_capabilities: Capabilities,
    pub tile_size: u16,
    pub displays: Vec<DisplayInfo>,
    pub auth_required: bool,
}

/// Server challenge for token-based BLAKE3 authentication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthChallenge {
    pub nonce: [u8; 32],
    pub realm: String,
}

/// Client authentication response carrying BLAKE3 keyed MAC over the server nonce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResponse {
    pub mac: [u8; 32],
}

/// Server authentication verification outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResult {
    pub accepted: bool,
    pub reason: String,
}

/// Monitor layout update sent whenever screens are added, removed, or resized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayTopology {
    pub displays: Vec<DisplayInfo>,
    pub active_display_id: Option<u32>,
}

/// Client request to focus streaming on a specific display (`None` = combined desktop / primary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectDisplay {
    pub display_id: Option<u32>,
}

/// Client request to dynamically resize the remote desktop (supported on X11 XRandR & virtual sessions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResizeRequest {
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub scale_millifactor: u32,
}

/// Dynamic quality / bandwidth hint from client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityHint {
    pub target_fps: u16,
    pub quality: u8,
    pub lossless_text: bool,
    pub request_keyframe: bool,
}

/// One encoded rectangular tile within a `FrameUpdate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedTile {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub codec: CodecId,
    pub data: Vec<u8>,
}

/// Incremental or keyframe display update composed of dirty tiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameUpdate {
    pub frame_id: u64,
    pub timestamp_us: u64,
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub full_frame: bool,
    pub tiles: Vec<EncodedTile>,
}

/// A complete H.264 access unit. Inter-frame references are internal to the decoder state;
/// `data` is Annex-B and includes SPS/PPS whenever `keyframe` is true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub frame_id: u64,
    pub timestamp_us: u64,
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Client acknowledgment for pacing and adaptive bitrate control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameAck {
    pub frame_id: u64,
    pub decode_time_us: u32,
}

/// Hardware/native cursor shape & hotspot update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorUpdate {
    pub visible: bool,
    pub hash: u64,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    /// Uncompressed RGBA8888 cursor pixels (empty when only position/visibility changed or hash unchanged).
    pub rgba: Vec<u8>,
}

/// Mouse button identifiers.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left = 1,
    Middle = 2,
    Right = 3,
    Back = 4,
    Forward = 5,
}

impl MouseButton {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Left),
            2 => Some(Self::Middle),
            3 => Some(Self::Right),
            4 => Some(Self::Back),
            5 => Some(Self::Forward),
            _ => None,
        }
    }
}

/// Keyboard modifier bitmask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Modifiers(pub u16);

impl Modifiers {
    pub const SHIFT: u16 = 1 << 0;
    pub const CTRL: u16 = 1 << 1;
    pub const ALT: u16 = 1 << 2;
    pub const SUPER: u16 = 1 << 3;
    pub const CAPS_LOCK: u16 = 1 << 4;
    pub const NUM_LOCK: u16 = 1 << 5;
    pub const ALT_GR: u16 = 1 << 6;

    pub const fn contains(self, flag: u16) -> bool {
        (self.0 & flag) == flag
    }
}

/// Absolute pointer movement event carrying both pixel and 0..65535 normalized coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerMove {
    pub display_id: u32,
    pub x: i16,
    pub y: i16,
    /// Normalized X position in [0, 65535] across the target display for HiDPI accuracy.
    pub normalized_x: u16,
    /// Normalized Y position in [0, 65535] across the target display for HiDPI accuracy.
    pub normalized_y: u16,
}

/// Mouse button press/release event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerButton {
    pub button: MouseButton,
    pub pressed: bool,
}

/// Mouse wheel scroll event (120 units = 1 discrete click, matching Win32 WHEEL_DELTA & Wayland value120).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerScroll {
    pub dx: i16,
    pub dy: i16,
    pub smooth: bool,
}

/// Keyboard press/release carrying both X11 KeySym and Linux evdev keycode for maximum DE compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    /// X11 KeySym (0 if unavailable).
    pub keysym: u32,
    /// Linux input-event-codes.h evdev keycode (0 if unavailable).
    pub evdev_keycode: u32,
    pub pressed: bool,
    pub modifiers: Modifiers,
}

/// Direct UTF-8 text injection (IME / CJK characters from client OS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextInput {
    pub text: String,
}

/// Bidirectional clipboard synchronization message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardUpdate {
    pub mime_type: String,
    pub sequence: u64,
    pub data: Vec<u8>,
}

/// Keep-alive ping/pong payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingPong {
    pub nonce: u64,
    pub timestamp_us: u64,
}

/// Periodic server telemetry snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStats {
    pub fps_x10: u16,
    pub capture_us: u32,
    pub encode_us: u32,
    pub kbps: u32,
    pub dirty_tile_ratio_pct: u8,
    pub frames_sent: u64,
    pub backend_name: String,
    /// Whole-frame video encoder serving this session, e.g. `h264_nvenc`; empty for tile
    /// streaming or until the first encoder has been opened.
    #[serde(default)]
    pub encoder_name: String,
}

/// Non-fatal or fatal diagnostic error notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorNotice {
    pub code: u32,
    pub fatal: bool,
    pub message: String,
}

/// Top-level FDP v1 protocol message enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FdpMessage {
    ClientHello(ClientHello),
    ServerHello(ServerHello),
    AuthChallenge(AuthChallenge),
    AuthResponse(AuthResponse),
    AuthResult(AuthResult),
    DisplayTopology(DisplayTopology),
    SelectDisplay(SelectDisplay),
    ResizeRequest(ResizeRequest),
    QualityHint(QualityHint),
    FrameUpdate(FrameUpdate),
    VideoFrame(VideoFrame),
    FrameAck(FrameAck),
    CursorUpdate(CursorUpdate),
    PointerMove(PointerMove),
    PointerButton(PointerButton),
    PointerScroll(PointerScroll),
    KeyEvent(KeyEvent),
    TextInput(TextInput),
    ClipboardUpdate(ClipboardUpdate),
    Ping(PingPong),
    Pong(PingPong),
    ServerStats(ServerStats),
    ErrorNotice(ErrorNotice),
    Disconnect { reason: String },
}

impl FdpMessage {
    pub fn msg_type(&self) -> MessageType {
        match self {
            Self::ClientHello(_) => MessageType::ClientHello,
            Self::ServerHello(_) => MessageType::ServerHello,
            Self::AuthChallenge(_) => MessageType::AuthChallenge,
            Self::AuthResponse(_) => MessageType::AuthResponse,
            Self::AuthResult(_) => MessageType::AuthResult,
            Self::DisplayTopology(_) => MessageType::DisplayTopology,
            Self::SelectDisplay(_) => MessageType::SelectDisplay,
            Self::ResizeRequest(_) => MessageType::ResizeRequest,
            Self::QualityHint(_) => MessageType::QualityHint,
            Self::FrameUpdate(_) => MessageType::FrameUpdate,
            Self::VideoFrame(_) => MessageType::VideoFrame,
            Self::FrameAck(_) => MessageType::FrameAck,
            Self::CursorUpdate(_) => MessageType::CursorUpdate,
            Self::PointerMove(_) => MessageType::PointerMove,
            Self::PointerButton(_) => MessageType::PointerButton,
            Self::PointerScroll(_) => MessageType::PointerScroll,
            Self::KeyEvent(_) => MessageType::KeyEvent,
            Self::TextInput(_) => MessageType::TextInput,
            Self::ClipboardUpdate(_) => MessageType::ClipboardUpdate,
            Self::Ping(_) => MessageType::Ping,
            Self::Pong(_) => MessageType::Pong,
            Self::ServerStats(_) => MessageType::ServerStats,
            Self::ErrorNotice(_) => MessageType::ErrorNotice,
            Self::Disconnect { .. } => MessageType::Disconnect,
        }
    }
}
