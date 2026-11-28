use crate::types::{
    GameDataProbeStatus, GameModuleInfo, HookConfig, HookInstallError, HookInstallStatus,
    HookResolutionSource, HookState, HookTargetConfig, InstalledHook, IntegerHookProbeStatus,
    MemoryProbeStatus, MemorySnapshot, PatternByte, PlayStateHookProbeStatus, PresenceState,
    PushadRegisters, Song,
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::Diagnostics::Debug::{FlushInstructionCache, ReadProcessMemory};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleA};
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualProtect, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

// Game-specific addresses and values.
const GAME_MODULE_NAME: &[u8] = b"chusanApp.exe\0";
const PLAY_STATE_VALUE_PLAYING: i32 = 2;
const PLAY_STATE_VALUE_SONG_SELECT: i32 = 3;

// Sentinel values used for hook caches.
const SONG_ID_UNSET: i32 = i32::MIN;
const DIFFICULTY_UNSET: i32 = i32::MIN;
const PLAYER_RATING_UNSET: i32 = i32::MIN;
const PLAY_STATE_UNSET: i32 = i32::MIN;

const MSVC_STRING_INLINE_CAPACITY: u32 = 15;
const MAX_GAME_STRING_BYTES: usize = 4096;

const GET_MUSIC_DATA_CALL_PATTERN: &[PatternByte] = &[
    PatternByte::Exact(0xE8),
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Exact(0x3B),
    PatternByte::Exact(0xB0),
    PatternByte::Exact(0x50),
    PatternByte::Exact(0x01),
    PatternByte::Exact(0x00),
    PatternByte::Exact(0x00),
];

// The validated getter's initialized database path, not a callable ABI.
const MUSIC_OWNER_PATTERN: &[PatternByte] = &[
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x0D),
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Exact(0xE8),
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Any,
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x4D),
    PatternByte::Exact(0xF4),
    PatternByte::Exact(0x64),
    PatternByte::Exact(0x89),
    PatternByte::Exact(0x0D),
];
const MAX_MUSIC_TREE_DEPTH: usize = 64;
const MAX_CHART_COUNT: usize = 16;
const CHART_RECORD_SIZE: usize = 0x40;

#[repr(C)]
#[derive(Copy, Clone)]
struct MsvcString {
    storage: [u8; 16],
    length: u32,
    capacity: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct StringId {
    id: i32,
    str_value: MsvcString,
    data: MsvcString,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct StdVector {
    first: u32,
    last: u32,
    end: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct MusicData {
    release_tag_name: StringId,
    disable_flag: u8,
    _padding0: [u8; 3],
    ex_type: i32,
    name: StringId,
    sort_name: MsvcString,
    artist_name: StringId,
    genre_names: StdVector,
    works_name: StringId,
    label_name: StringId,
    jaket_file: MsvcString,
    first_lock: u8,
    enable_ultima: u8,
    is_gift_music: u8,
    _padding1: u8,
    release_date: i32,
    priority: i32,
    cue_file_name: StringId,
    worlds_end_tag_name: StringId,
    star_dif_type: i32,
    stage_name: StringId,
    fumens: StdVector,
    data_name: MsvcString,
}

const _: [(); 24] = [(); std::mem::size_of::<MsvcString>()];
const _: [(); 52] = [(); std::mem::size_of::<StringId>()];
const _: [(); 12] = [(); std::mem::size_of::<StdVector>()];
const _: [(); 536] = [(); std::mem::size_of::<MusicData>()];

// Never call game functions from the Discord worker. Their C++ reference/stack
// arguments and TLS assumptions are not a stable public interface.
static GET_MUSIC_DATA_ADDR: OnceLock<Option<usize>> = OnceLock::new();
static MUSIC_OWNER_ADDR: OnceLock<Option<usize>> = OnceLock::new();

// PE header offsets used when scanning the module image.
const PE_LFANEW_OFFSET: usize = 0x3C;
const PE_SIZE_OF_IMAGE_OFFSET: usize = 0x50;

// Cached values captured from runtime hooks.
static SONG_ID_HOOK_STATE: HookState = HookState::new();
static LAST_HOOKED_SONG_ID: AtomicI32 = AtomicI32::new(SONG_ID_UNSET);

const MATE_SELECTION_COPY_PATTERN: &[PatternByte] = &[
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x54),
    PatternByte::Exact(0x24),
    PatternByte::Exact(0x04),
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x02),
    PatternByte::Exact(0x89),
    PatternByte::Exact(0x01),
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x04),
    PatternByte::Exact(0x89),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x04),
    PatternByte::Exact(0x0F),
    PatternByte::Exact(0xB6),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x08),
    PatternByte::Exact(0x88),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x08),
    PatternByte::Exact(0x0F),
    PatternByte::Exact(0xB6),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x09),
    PatternByte::Exact(0x88),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x09),
    PatternByte::Exact(0x0F),
    PatternByte::Exact(0xB6),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x0A),
    PatternByte::Exact(0x88),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x0A),
    PatternByte::Exact(0x0F),
    PatternByte::Exact(0xB6),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x0B),
    PatternByte::Exact(0x88),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x0B),
    PatternByte::Exact(0x0F),
    PatternByte::Exact(0xB6),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x0C),
    PatternByte::Exact(0x88),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x0C),
    PatternByte::Exact(0x0F),
    PatternByte::Exact(0xB6),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x0D),
    PatternByte::Exact(0x88),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x0D),
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x10),
    PatternByte::Exact(0x89),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x10),
    PatternByte::Exact(0x8A),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x14),
    PatternByte::Exact(0x88),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x14),
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x18),
    PatternByte::Exact(0x89),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x18),
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x1C),
    PatternByte::Exact(0x89),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x1C),
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0x42),
    PatternByte::Exact(0x20),
    PatternByte::Exact(0x89),
    PatternByte::Exact(0x41),
    PatternByte::Exact(0x20),
    PatternByte::Exact(0x8B),
    PatternByte::Exact(0xC1),
    PatternByte::Exact(0xC2),
    PatternByte::Exact(0x04),
    PatternByte::Exact(0x00),
];

// Mate 2.50 outlines the selection copy into a thiscall helper. Its only direct
// caller is the same selection-update path that older builds inlined.
// At this store EAX is still the song ID; the following MOV loads difficulty
// into AL from EDX (not the ESI/MOVZX sequence used by X-VERSE).
const SONG_ID_MATE_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0x3B,
    overwrite_len: 6,
    fallback_rva: 0x0089B23B,
    pattern: MATE_SELECTION_COPY_PATTERN,
};

const SONG_ID_CURRENT_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 7,
    fallback_rva: 0x0085BB83,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x10),
        PatternByte::Exact(0x0F),
        PatternByte::Exact(0xB6),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x14),
        PatternByte::Exact(0x88),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x14),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x18),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x18),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x1C),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x1C),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x20),
    ],
};

const SONG_ID_OLD_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 7,
    fallback_rva: 0x008C4FB7,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x10),
        PatternByte::Exact(0x0F),
        PatternByte::Exact(0xB6),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x14),
        PatternByte::Exact(0x88),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x14),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x18),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x18),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x1C),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x1C),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x20),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x20),
        PatternByte::Exact(0x8D),
        PatternByte::Exact(0x73),
        PatternByte::Exact(0x08),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0xCE),
        PatternByte::Exact(0xE8),
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
    ],
};

const SONG_ID_HOOK: HookConfig = HookConfig {
    name: "song ID",
    targets: &[
        SONG_ID_MATE_TARGET,
        SONG_ID_CURRENT_TARGET,
        SONG_ID_OLD_TARGET,
    ],
    callback: song_id_hook_callback,
};

static DIFFICULTY_HOOK_STATE: HookState = HookState::new();
static LAST_HOOKED_DIFFICULTY: AtomicI32 = AtomicI32::new(DIFFICULTY_UNSET);

const DIFFICULTY_MATE_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0x41,
    overwrite_len: 6,
    fallback_rva: 0x0089B241,
    pattern: MATE_SELECTION_COPY_PATTERN,
};

const DIFFICULTY_CURRENT_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x0085BB8A,
    pattern: &[
        PatternByte::Exact(0x88),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x14),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x18),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x18),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x1C),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x1C),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x20),
    ],
};

const DIFFICULTY_OLD_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x008C4FBE,
    pattern: &[
        PatternByte::Exact(0x88),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x14),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x18),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x18),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x1C),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x1C),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x46),
        PatternByte::Exact(0x20),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x41),
        PatternByte::Exact(0x20),
        PatternByte::Exact(0x8D),
        PatternByte::Exact(0x73),
        PatternByte::Exact(0x08),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0xCE),
        PatternByte::Exact(0xE8),
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
    ],
};

const DIFFICULTY_HOOK: HookConfig = HookConfig {
    name: "difficulty",
    targets: &[
        DIFFICULTY_MATE_TARGET,
        DIFFICULTY_CURRENT_TARGET,
        DIFFICULTY_OLD_TARGET,
    ],
    callback: difficulty_hook_callback,
};

static PLAYER_RATING_HOOK_STATE: HookState = HookState::new();
static LAST_HOOKED_PLAYER_RATING: AtomicI32 = AtomicI32::new(PLAYER_RATING_UNSET);

const PLAYER_RATING_MATE_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x0072241D,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x90),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0xB4),
        PatternByte::Exact(0x2F),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x0F),
        PatternByte::Exact(0x95),
        PatternByte::Exact(0xC3),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x94),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0xB0),
        PatternByte::Exact(0x2F),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
    ],
};

const PLAYER_RATING_247_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x0070A0ED,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x90),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0x5C),
        PatternByte::Exact(0x2C),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x0F),
        PatternByte::Exact(0x95),
        PatternByte::Exact(0xC3),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x94),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0x58),
        PatternByte::Exact(0x2C),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
    ],
};

const PLAYER_RATING_XVERSE_X_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x00709C9D,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x90),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0x0C),
        PatternByte::Exact(0x2C),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x0F),
        PatternByte::Exact(0x95),
        PatternByte::Exact(0xC3),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x94),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0x08),
        PatternByte::Exact(0x2C),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
    ],
};

const PLAYER_RATING_CURRENT_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x006FFC9D,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x90),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0xC4),
        PatternByte::Exact(0x2B),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x0F),
        PatternByte::Exact(0x95),
        PatternByte::Exact(0xC3),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x94),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0xC0),
        PatternByte::Exact(0x2B),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
    ],
};

const PLAYER_RATING_OLD_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x007579CA,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x90),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0xFC),
        PatternByte::Exact(0x2A),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x94),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x81),
        PatternByte::Exact(0xF8),
        PatternByte::Exact(0x2A),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x82),
        PatternByte::Exact(0x98),
        PatternByte::Exact(0x01),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x00),
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0x07),
    ],
};

const PLAYER_RATING_HOOK: HookConfig = HookConfig {
    name: "player rating",
    targets: &[
        PLAYER_RATING_MATE_TARGET,
        PLAYER_RATING_247_TARGET,
        PLAYER_RATING_XVERSE_X_TARGET,
        PLAYER_RATING_CURRENT_TARGET,
        PLAYER_RATING_OLD_TARGET,
    ],
    callback: player_rating_hook_callback,
};

static PLAY_STATE_ENTER_HOOK_STATE: HookState = HookState::new();
static PLAY_STATE_EXIT_HOOK_STATE: HookState = HookState::new();
static LAST_HOOKED_PLAY_STATE: AtomicI32 = AtomicI32::new(PLAY_STATE_UNSET);

const PLAY_STATE_ENTER_CURRENT_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x00F5BF9E,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x1D),
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x70),
        PatternByte::Exact(0x04),
        PatternByte::Exact(0x5B),
    ],
};

const PLAY_STATE_ENTER_OLD_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x00FA83AC,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x1D),
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x30),
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x70),
        PatternByte::Exact(0x04),
        PatternByte::Exact(0x5B),
    ],
};

const PLAY_STATE_ENTER_HOOK: HookConfig = HookConfig {
    name: "play-state enter",
    targets: &[PLAY_STATE_ENTER_CURRENT_TARGET, PLAY_STATE_ENTER_OLD_TARGET],
    callback: play_state_enter_hook_callback,
};

const PLAY_STATE_EXIT_CURRENT_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x00F5D8AC,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x1D),
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Exact(0x5F),
        PatternByte::Exact(0x5B),
    ],
};

const PLAY_STATE_EXIT_OLD_TARGET: HookTargetConfig = HookTargetConfig {
    hook_offset: 0,
    overwrite_len: 6,
    fallback_rva: 0x00FA993F,
    pattern: &[
        PatternByte::Exact(0x89),
        PatternByte::Exact(0x1D),
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Any,
        PatternByte::Exact(0x8B),
        PatternByte::Exact(0xC6),
        PatternByte::Exact(0x5F),
        PatternByte::Exact(0x5B),
    ],
};

const PLAY_STATE_EXIT_HOOK: HookConfig = HookConfig {
    name: "play-state exit",
    targets: &[PLAY_STATE_EXIT_CURRENT_TARGET, PLAY_STATE_EXIT_OLD_TARGET],
    callback: play_state_exit_hook_callback,
};

// Public API used by the rest of the DLL.
pub(crate) unsafe fn read_presence_state_from_memory(
    songs_by_id: &Arc<RwLock<HashMap<i32, Song>>>,
    was_playing: bool,
    last_song_id: &mut i32,
    latched_song_id: &mut Option<i32>,
    latched_difficulty: &mut Option<i32>,
) -> Option<(bool, PresenceState)> {
    let current_player_rating = current_hooked_player_rating();
    let is_playing = is_playing_now();
    if !is_playing {
        reset_play_latches(last_song_id, latched_song_id, latched_difficulty);
        return Some((
            false,
            PresenceState::Default {
                player_rating: current_player_rating,
            },
        ));
    }

    let live_song_id = current_hooked_song_id();
    let current_difficulty = current_hooked_difficulty();

    if !was_playing {
        let Some(song_id) = live_song_id.filter(|song_id| *song_id != -1) else {
            reset_play_latches(last_song_id, latched_song_id, latched_difficulty);
            return Some((
                false,
                PresenceState::Default {
                    player_rating: current_player_rating,
                },
            ));
        };

        let Some(difficulty) = current_difficulty else {
            reset_play_latches(last_song_id, latched_song_id, latched_difficulty);
            return Some((
                false,
                PresenceState::Default {
                    player_rating: current_player_rating,
                },
            ));
        };

        *latched_song_id = Some(song_id);
        *latched_difficulty = Some(difficulty);
        crate::logging::log_started_playing(Some(song_id));
    }

    let current_song_id = *latched_song_id;
    let current_difficulty = latched_difficulty.or(current_difficulty).unwrap_or(-1);

    let desired_presence_state = crate::resolve_playing_presence_state(
        songs_by_id,
        current_song_id,
        current_difficulty,
        current_player_rating,
        last_song_id,
    );
    Some((true, desired_presence_state))
}

pub(crate) unsafe fn read_song_from_game(song_id: i32) -> Option<Song> {
    let owner_addr = music_owner_addr()?;
    // owner->database->tree header. All pointers and records are copied with
    // ReadProcessMemory; unreadable/uninitialized state becomes missing metadata.
    let owner = read_u32(owner_addr)? as usize;
    if owner == 0 {
        return None;
    }
    let database = read_u32(owner.checked_add(4)?)? as usize;
    read_song_from_database(database, song_id)
}

unsafe fn read_song_from_database(database: usize, song_id: i32) -> Option<Song> {
    let (head, node) = find_music_node(database, song_id)?;
    let music_data = read_memory::<MusicData>(node.checked_add(0x14)?)?;
    let song = song_from_music_data(song_id, &music_data)?;
    // If a concurrent database update removed/replaced the record, discard the
    // snapshot. Memory safety does not depend on the game's lifetime or locks.
    (find_music_node(database, song_id)? == (head, node)).then_some(song)
}

unsafe fn find_music_node(database: usize, song_id: i32) -> Option<(usize, usize)> {
    if database == 0 || song_id < 0 {
        return None;
    }
    let head = read_u32(database)? as usize;
    if head == 0 || read_memory::<u8>(head.checked_add(0x0D)?)? != 1 {
        return None;
    }
    let mut node = read_u32(head.checked_add(4)?)? as usize;
    for _ in 0..MAX_MUSIC_TREE_DEPTH {
        if node == 0 || node == head {
            return None;
        }
        if read_memory::<u8>(node.checked_add(0x0D)?)? != 0 {
            return None;
        }
        let key = read_i32(node.checked_add(0x10)?)?;
        if song_id == key {
            return Some((head, node));
        }
        let child_offset = if song_id < key { 0 } else { 8 };
        node = read_u32(node.checked_add(child_offset)?)? as usize;
    }
    None // Cyclic/corrupt trees cannot hang the game or the Discord worker.
}

unsafe fn song_from_music_data(song_id: i32, music_data: &MusicData) -> Option<Song> {
    let title = string_id_text(&music_data.name)
        .or_else(|| read_msvc_string(&music_data.sort_name).and_then(non_empty_string))?;
    let artist =
        string_id_text(&music_data.artist_name).unwrap_or_else(|| "Unknown Artist".to_string());
    Some(Song {
        id: song_id.to_string(),
        title,
        artist,
        chart_levels: read_chart_levels(&music_data.fumens),
    })
}

unsafe fn read_chart_levels(charts: &StdVector) -> [Option<String>; 5] {
    let empty = || std::array::from_fn(|_| None);
    let first = charts.first as usize;
    let last = charts.last as usize;
    let end = charts.end as usize;
    let Some(bytes) = last.checked_sub(first) else {
        return empty();
    };
    if first == 0
        || last > end
        || bytes % CHART_RECORD_SIZE != 0
        || bytes / CHART_RECORD_SIZE > MAX_CHART_COUNT
    {
        return empty();
    }
    let Some(records) = read_bytes(first, bytes) else {
        return empty();
    };
    std::array::from_fn(|difficulty| {
        let record =
            records.get(difficulty * CHART_RECORD_SIZE..(difficulty + 1) * CHART_RECORD_SIZE)?;
        let whole = i32::from_le_bytes(record[0x1C..0x20].try_into().ok()?);
        let fractional = i32::from_le_bytes(record[0x20..0x24].try_into().ok()?);
        if !(0..100).contains(&fractional) {
            return None;
        }
        format_internal_level(whole.checked_mul(100)?.checked_add(fractional)?)
    })
}

pub(crate) fn install_runtime_hooks() -> Vec<HookInstallStatus> {
    static RESULTS: OnceLock<Vec<HookInstallStatus>> = OnceLock::new();
    RESULTS
        .get_or_init(|| {
            let hooks = [
                (&SONG_ID_HOOK_STATE, &SONG_ID_HOOK),
                (&DIFFICULTY_HOOK_STATE, &DIFFICULTY_HOOK),
                (&PLAYER_RATING_HOOK_STATE, &PLAYER_RATING_HOOK),
                (&PLAY_STATE_ENTER_HOOK_STATE, &PLAY_STATE_ENTER_HOOK),
                (&PLAY_STATE_EXIT_HOOK_STATE, &PLAY_STATE_EXIT_HOOK),
            ];
            let configs: Vec<_> = hooks.iter().map(|(_, config)| *config).collect();
            // Signatures can share context. Resolve the entire batch against the
            // pristine image before the first detour changes any of those bytes.
            let resolved = match unsafe { get_module_handle() } {
                Some(module) => unsafe { resolve_hook_targets(module as usize, &configs) },
                None => configs
                    .iter()
                    .map(|_| Err(HookInstallError::GameModuleHandleNotFound))
                    .collect(),
            };
            hooks
                .into_iter()
                .zip(resolved)
                .map(|((state, config), target)| install_runtime_hook(state, config, target))
                .collect()
        })
        .clone()
}

pub(crate) fn resolved_game_module() -> Option<GameModuleInfo> {
    unsafe {
        let module_handle = get_module_handle()?;
        Some(GameModuleInfo {
            path: module_path(module_handle as HMODULE),
            base_addr: module_handle as usize,
        })
    }
}

pub(crate) fn memory_probe_status() -> MemoryProbeStatus {
    MemoryProbeStatus {
        module: resolved_game_module(),
        song_id: IntegerHookProbeStatus {
            installed: SONG_ID_HOOK_STATE.installed.load(Ordering::Relaxed),
            target_addr: SONG_ID_HOOK_STATE.target_addr(),
            cached_value: current_hooked_song_id(),
        },
        difficulty: IntegerHookProbeStatus {
            installed: DIFFICULTY_HOOK_STATE.installed.load(Ordering::Relaxed),
            target_addr: DIFFICULTY_HOOK_STATE.target_addr(),
            cached_value: current_hooked_difficulty(),
        },
        player_rating: IntegerHookProbeStatus {
            installed: PLAYER_RATING_HOOK_STATE.installed.load(Ordering::Relaxed),
            target_addr: PLAYER_RATING_HOOK_STATE.target_addr(),
            cached_value: current_hooked_player_rating(),
        },
        play_state: PlayStateHookProbeStatus {
            enter_installed: PLAY_STATE_ENTER_HOOK_STATE
                .installed
                .load(Ordering::Relaxed),
            enter_target_addr: PLAY_STATE_ENTER_HOOK_STATE.target_addr(),
            exit_installed: PLAY_STATE_EXIT_HOOK_STATE.installed.load(Ordering::Relaxed),
            exit_target_addr: PLAY_STATE_EXIT_HOOK_STATE.target_addr(),
            cached_value: current_hooked_play_state(),
        },
        game_data: GameDataProbeStatus {
            get_music_data_addr: get_music_data_addr(),
            music_owner_addr: music_owner_addr(),
        },
    }
}

pub(crate) fn memory_snapshot() -> MemorySnapshot {
    unsafe {
        MemorySnapshot {
            is_playing: Some(is_playing_now()),
            song_id: current_hooked_song_id(),
            difficulty: current_hooked_difficulty(),
            player_rating: current_hooked_player_rating(),
        }
    }
}

fn get_music_data_addr() -> Option<usize> {
    *GET_MUSIC_DATA_ADDR.get_or_init(|| unsafe { resolve_get_music_data_addr() })
}

fn music_owner_addr() -> Option<usize> {
    *MUSIC_OWNER_ADDR.get_or_init(|| unsafe {
        let base = get_module_handle()? as usize;
        resolve_music_owner_addr(base, module_size(base)?, get_music_data_addr()?)
    })
}

unsafe fn resolve_get_music_data_addr() -> Option<usize> {
    let module_base = get_module_handle()? as usize;
    let module_size = module_size(module_base)?;
    find_relative_call_target(module_base, module_size, GET_MUSIC_DATA_CALL_PATTERN)
}

// Follow only bounded E9 thunks in the validated image. Decoding addresses is
// deliberately separate from executing them: an unfamiliar build fails closed.
unsafe fn follow_game_thunks(base: usize, size: usize, mut address: usize) -> Option<usize> {
    let end = base.checked_add(size)?;
    for _ in 0..4 {
        if address < base || address.checked_add(5)? > end {
            return None;
        }
        if read_memory::<u8>(address)? != 0xE9 {
            return Some(address);
        }
        address = relative_call_target(address)?;
    }
    None
}

unsafe fn resolve_music_owner_addr(base: usize, size: usize, getter: usize) -> Option<usize> {
    let getter = follow_game_thunks(base, size, getter)?;
    let body = read_bytes(getter, 32)?;
    // C++ map lookup: save ECX reference, obtain database, load sentinel/root.
    if body[..5] != [0x56, 0x57, 0x8B, 0xF9, 0xE8]
        || body[9..16] != [0x8B, 0x10, 0x8B, 0xC2, 0x8B, 0x72, 0x04]
    {
        return None;
    }
    let singleton = follow_game_thunks(base, size, relative_call_target(getter + 4)?)?;
    let singleton_body = read_bytes(singleton, 128)?;
    let mut hits = singleton_body
        .windows(MUSIC_OWNER_PATTERN.len())
        .enumerate()
        .filter(|(_, w)| {
            w.iter()
                .zip(MUSIC_OWNER_PATTERN)
                .all(|(b, p)| pattern_byte_matches(*b, *p))
        });
    let offset = hits.next()?.0;
    if hits.next().is_some() {
        return None;
    }
    let owner =
        u32::from_le_bytes(singleton_body[offset + 2..offset + 6].try_into().ok()?) as usize;
    let end = base.checked_add(size)?;
    if owner < base || owner.checked_add(4)? > end {
        return None;
    }
    let accessor = follow_game_thunks(base, size, relative_call_target(singleton + offset + 6)?)?;
    // This getter must return owner->database at offset 4, not another table.
    (read_bytes(accessor, 4)? == [0x8B, 0x41, 0x04, 0xC3]).then_some(owner)
}

unsafe fn string_id_text(string_id: &StringId) -> Option<String> {
    read_msvc_string(&string_id.data)
        .and_then(non_empty_string)
        .or_else(|| read_msvc_string(&string_id.str_value).and_then(non_empty_string))
}

unsafe fn read_msvc_string(value: &MsvcString) -> Option<String> {
    let len = usize::try_from(value.length).ok()?;
    if len == 0 {
        return Some(String::new());
    }

    if len > MAX_GAME_STRING_BYTES || len > value.capacity as usize {
        return None;
    }

    let bytes = if value.capacity <= MSVC_STRING_INLINE_CAPACITY {
        if len > value.storage.len() {
            return None;
        }
        value.storage[..len].to_vec()
    } else {
        let addr = u32::from_le_bytes(value.storage[..4].try_into().ok()?) as usize;
        read_bytes(addr, len)?
    };

    Some(
        String::from_utf8_lossy(&bytes)
            .trim_end_matches('\0')
            .to_string(),
    )
}

fn non_empty_string(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn format_internal_level(level: i32) -> Option<String> {
    if !(1..=3000).contains(&level) {
        return None;
    }

    let whole = level / 100;
    let fractional = level % 100;

    if fractional == 0 {
        Some(format!("{whole}.0"))
    } else if fractional % 10 == 0 {
        Some(format!("{whole}.{}", fractional / 10))
    } else {
        Some(format!("{whole}.{fractional:02}"))
    }
}

// Presence-state reconstruction from cached hook values.
fn reset_play_latches(
    last_song_id: &mut i32,
    latched_song_id: &mut Option<i32>,
    latched_difficulty: &mut Option<i32>,
) {
    *last_song_id = -1;
    *latched_song_id = None;
    *latched_difficulty = None;
}

unsafe fn is_playing_now() -> bool {
    read_live_play_state()
        .or_else(current_hooked_play_state)
        .unwrap_or(false)
}

fn current_cached_i32(cache: &AtomicI32, unset: i32) -> Option<i32> {
    match cache.load(Ordering::Relaxed) {
        value if value == unset => None,
        value => Some(value),
    }
}

fn current_hooked_song_id() -> Option<i32> {
    current_cached_i32(&LAST_HOOKED_SONG_ID, SONG_ID_UNSET)
}

fn current_hooked_difficulty() -> Option<i32> {
    current_cached_i32(&LAST_HOOKED_DIFFICULTY, DIFFICULTY_UNSET)
}

fn current_hooked_player_rating() -> Option<i32> {
    current_cached_i32(&LAST_HOOKED_PLAYER_RATING, PLAYER_RATING_UNSET)
}

fn current_hooked_play_state() -> Option<bool> {
    decode_play_state(LAST_HOOKED_PLAY_STATE.load(Ordering::Relaxed))
}

fn decode_play_state(value: i32) -> Option<bool> {
    match value {
        PLAY_STATE_UNSET => None,
        PLAY_STATE_VALUE_PLAYING => Some(true),
        PLAY_STATE_VALUE_SONG_SELECT => Some(false),
        _ => None,
    }
}

unsafe fn read_live_play_state() -> Option<bool> {
    let module_base = get_module_handle()? as usize;
    let size = module_size(module_base)?;
    for hook in [&PLAY_STATE_ENTER_HOOK_STATE, &PLAY_STATE_EXIT_HOOK_STATE] {
        // The trampoline retains the original MOV [absolute-address], EBX.
        // Read its relocated operand, not the patched target's JMP bytes and
        // not a fixed data RVA from another game version.
        let trampoline = hook.trampoline.load(Ordering::Relaxed);
        if let Some(addr) = play_state_addr_from_trampoline(trampoline, module_base, size) {
            if let Some(state) = read_i32(addr).and_then(decode_play_state) {
                return Some(state);
            }
        }
    }
    None
}

unsafe fn play_state_addr_from_trampoline(
    trampoline: usize,
    module_base: usize,
    module_len: usize,
) -> Option<usize> {
    if read_memory::<u16>(trampoline)? != 0x1D89 {
        return None;
    }
    let addr = read_u32(trampoline.checked_add(2)?)? as usize;
    let end = module_base.checked_add(module_len)?;
    (addr >= module_base && addr.checked_add(4)? <= end).then_some(addr)
}

// Hook callbacks receive the saved register snapshot from the assembly stub.
unsafe extern "system" fn song_id_hook_callback(registers: *const PushadRegisters) {
    let Some(registers) = registers.as_ref() else {
        return;
    };

    let song_id = registers.eax as i32;
    LAST_HOOKED_SONG_ID.store(song_id, Ordering::Relaxed);
}

unsafe extern "system" fn difficulty_hook_callback(registers: *const PushadRegisters) {
    let Some(registers) = registers.as_ref() else {
        return;
    };

    let difficulty = (registers.eax & 0xFF) as i32;
    if (0..=4).contains(&difficulty) {
        LAST_HOOKED_DIFFICULTY.store(difficulty, Ordering::Relaxed);
    }
}

unsafe extern "system" fn player_rating_hook_callback(registers: *const PushadRegisters) {
    let Some(registers) = registers.as_ref() else {
        return;
    };

    let player_rating = registers.eax as i32;
    if player_rating > 0 {
        LAST_HOOKED_PLAYER_RATING.store(player_rating, Ordering::Relaxed);
    } else {
        LAST_HOOKED_PLAYER_RATING.store(PLAYER_RATING_UNSET, Ordering::Relaxed);
    }
}

unsafe extern "system" fn play_state_enter_hook_callback(registers: *const PushadRegisters) {
    capture_play_state_from_ebx(registers);
}

unsafe extern "system" fn play_state_exit_hook_callback(registers: *const PushadRegisters) {
    capture_play_state_from_ebx(registers);
}

unsafe fn capture_play_state_from_ebx(registers: *const PushadRegisters) {
    let Some(registers) = registers.as_ref() else {
        return;
    };

    let play_state = registers.ebx as i32;
    if decode_play_state(play_state).is_some() {
        LAST_HOOKED_PLAY_STATE.store(play_state, Ordering::Relaxed);
    }
}

// Runtime hook installation and detour patching.
fn install_runtime_hook(
    state: &HookState,
    config: &HookConfig,
    resolved: Result<ResolvedHookTarget, HookInstallError>,
) -> HookInstallStatus {
    state.once.call_once(|| unsafe {
        match resolved.and_then(|target| install_resolved_hook(config, target)) {
            Ok(install) => state.store_install(install),
            Err(error) => state.store_error(error),
        }
    });

    HookInstallStatus {
        name: config.name,
        target_addr: state.target_addr(),
        resolution_source: state.resolution_source(),
        error: state.install_error.get().cloned(),
    }
}

unsafe fn resolve_hook_targets(
    module_base: usize,
    configs: &[&HookConfig],
) -> Vec<Result<ResolvedHookTarget, HookInstallError>> {
    configs
        .iter()
        .map(|config| {
            resolve_hook_target(module_base, config)
                .ok_or(HookInstallError::HookSignatureNotFound(config.name))
        })
        .collect()
}

unsafe fn install_resolved_hook(
    config: &HookConfig,
    resolved_target: ResolvedHookTarget,
) -> Result<InstalledHook, HookInstallError> {
    let target_addr = resolved_target.addr;
    let trampoline_addr = create_trampoline(target_addr, resolved_target.overwrite_len)?;
    let stub_addr = create_hook_stub(trampoline_addr, config.callback)?;
    patch_hook_target(target_addr, resolved_target.overwrite_len, stub_addr)?;

    Ok(InstalledHook {
        target_addr,
        trampoline_addr,
        stub_addr,
        resolution_source: resolved_target.source,
    })
}

struct ResolvedHookTarget {
    addr: usize,
    overwrite_len: usize,
    source: HookResolutionSource,
}

unsafe fn resolve_hook_target(
    module_base: usize,
    config: &HookConfig,
) -> Option<ResolvedHookTarget> {
    for target in config.targets {
        if let Some(addr) = verify_hook_fallback_target(
            module_base,
            target.fallback_rva,
            target.hook_offset,
            target.pattern,
        ) {
            return Some(ResolvedHookTarget {
                addr,
                overwrite_len: target.overwrite_len,
                source: HookResolutionSource::HardcodedAddress,
            });
        }
    }

    for target in config.targets {
        if let Some(addr) = find_hook_target(module_base, target.pattern) {
            return Some(ResolvedHookTarget {
                addr: addr.checked_add(target.hook_offset)?,
                overwrite_len: target.overwrite_len,
                source: HookResolutionSource::PatternScan,
            });
        }
    }

    None
}

unsafe fn create_trampoline(
    target_addr: usize,
    overwrite_len: usize,
) -> Result<usize, HookInstallError> {
    let trampoline_size = overwrite_len + 5;
    let trampoline_addr = allocate_executable_block(trampoline_size)?;
    ptr::copy_nonoverlapping(
        target_addr as *const u8,
        trampoline_addr as *mut u8,
        overwrite_len,
    );

    write_relative_jump(trampoline_addr + overwrite_len, target_addr + overwrite_len)?;

    Ok(trampoline_addr)
}

unsafe fn create_hook_stub(
    trampoline_addr: usize,
    callback: unsafe extern "system" fn(*const PushadRegisters),
) -> Result<usize, HookInstallError> {
    // pushfd; pushad; push esp; mov eax, callback; call eax; popad; popfd; jmp.
    // In particular, the rating MOV is between CMP and SETNE: preserving only
    // registers corrupts the game's comparison flags when the callback runs.
    let stub_size = 17usize;
    let stub_addr = allocate_executable_block(stub_size)?;
    let mut cursor = stub_addr as *mut u8;

    *cursor = 0x9C;
    cursor = cursor.add(1);

    *cursor = 0x60;
    cursor = cursor.add(1);

    *cursor = 0x54;
    cursor = cursor.add(1);

    *cursor = 0xB8;
    cursor = cursor.add(1);
    ptr::write_unaligned(cursor as *mut u32, callback as *const () as usize as u32);
    cursor = cursor.add(4);

    *cursor = 0xFF;
    *cursor.add(1) = 0xD0;
    cursor = cursor.add(2);

    *cursor = 0x61;
    cursor = cursor.add(1);

    *cursor = 0x9D;
    cursor = cursor.add(1);

    *cursor = 0xE9;
    cursor = cursor.add(1);
    let jump_back_from = cursor as usize - 1;
    ptr::write_unaligned(
        cursor as *mut i32,
        relative_jump_offset(jump_back_from, trampoline_addr)?,
    );

    Ok(stub_addr)
}

unsafe fn patch_hook_target(
    target_addr: usize,
    overwrite_len: usize,
    stub_addr: usize,
) -> Result<(), HookInstallError> {
    let mut old_protect = 0u32;
    if VirtualProtect(
        target_addr as *const c_void,
        overwrite_len,
        PAGE_EXECUTE_READWRITE,
        &mut old_protect,
    ) == 0
    {
        return Err(HookInstallError::VirtualProtectFailed);
    }

    write_relative_jump(target_addr, stub_addr)?;
    for offset in 5..overwrite_len {
        let nop_addr =
            add_offset(target_addr, offset).ok_or(HookInstallError::HookPatchOverflow)?;
        *(nop_addr as *mut u8) = 0x90;
    }

    let _ = FlushInstructionCache(
        GetCurrentProcess(),
        target_addr as *const c_void,
        overwrite_len,
    );

    let mut restore_protect = 0u32;
    let _ = VirtualProtect(
        target_addr as *const c_void,
        overwrite_len,
        old_protect,
        &mut restore_protect,
    );

    Ok(())
}

unsafe fn allocate_executable_block(size: usize) -> Result<usize, HookInstallError> {
    let block = VirtualAlloc(
        ptr::null_mut(),
        size,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_EXECUTE_READWRITE,
    ) as usize;

    if block == 0 {
        Err(HookInstallError::ExecutableBlockAllocationFailed)
    } else {
        Ok(block)
    }
}

unsafe fn write_relative_jump(from_addr: usize, to_addr: usize) -> Result<(), HookInstallError> {
    *(from_addr as *mut u8) = 0xE9;
    let offset = relative_jump_offset(from_addr, to_addr)?;
    ptr::write_unaligned((from_addr + 1) as *mut i32, offset);
    Ok(())
}

fn relative_jump_offset(from_addr: usize, to_addr: usize) -> Result<i32, HookInstallError> {
    let from_next = from_addr
        .checked_add(5)
        .ok_or(HookInstallError::RelativeJumpSourceOverflow)?;
    let distance = to_addr as isize - from_next as isize;
    i32::try_from(distance).map_err(|_| HookInstallError::RelativeJumpOutOfRange)
}

// Module resolution and memory-reading helpers.
unsafe fn get_module_handle() -> Option<isize> {
    let module_handle = GetModuleHandleA(GAME_MODULE_NAME.as_ptr());
    (module_handle != 0).then_some(module_handle)
}

unsafe fn module_path(module: HMODULE) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 260];

    loop {
        let len = GetModuleFileNameW(module, buffer.as_mut_ptr(), buffer.len() as u32) as usize;
        if len == 0 {
            return None;
        }

        if len < buffer.len() - 1 {
            buffer.truncate(len);
            return Some(PathBuf::from(String::from_utf16_lossy(&buffer)));
        }

        if buffer.len() >= 32_768 {
            return None;
        }

        buffer.resize(buffer.len() * 2, 0);
    }
}

unsafe fn read_memory<T: Copy>(addr: usize) -> Option<T> {
    if addr == 0 {
        return None;
    }

    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let mut bytes_read = 0usize;
    let success = ReadProcessMemory(
        GetCurrentProcess(),
        addr as *const c_void,
        value.as_mut_ptr() as *mut c_void,
        std::mem::size_of::<T>(),
        &mut bytes_read,
    );

    if success == 0 || bytes_read != std::mem::size_of::<T>() {
        return None;
    }

    Some(value.assume_init())
}

unsafe fn read_bytes(addr: usize, len: usize) -> Option<Vec<u8>> {
    if addr == 0 || len > MAX_GAME_STRING_BYTES {
        return None;
    }

    if len == 0 {
        return Some(Vec::new());
    }

    let mut bytes = vec![0u8; len];
    let mut bytes_read = 0usize;
    let success = ReadProcessMemory(
        GetCurrentProcess(),
        addr as *const c_void,
        bytes.as_mut_ptr() as *mut c_void,
        len,
        &mut bytes_read,
    );

    if success == 0 || bytes_read != len {
        return None;
    }

    Some(bytes)
}

unsafe fn read_i32(addr: usize) -> Option<i32> {
    read_memory::<i32>(addr)
}

unsafe fn read_u32(addr: usize) -> Option<u32> {
    read_memory::<u32>(addr)
}

fn add_offset(addr: usize, offset: usize) -> Option<usize> {
    addr.checked_add(offset)
}

// Signature matching helpers.
unsafe fn find_hook_target(module_base: usize, pattern: &[PatternByte]) -> Option<usize> {
    find_pattern(module_base, module_size(module_base)?, pattern)
}

unsafe fn find_relative_call_target(
    module_base: usize,
    module_size: usize,
    pattern: &[PatternByte],
) -> Option<usize> {
    if pattern.is_empty() || module_size < pattern.len() {
        return None;
    }

    let module_end = module_base.checked_add(module_size)?;
    let module_bytes = std::slice::from_raw_parts(module_base as *const u8, module_size);
    for offset in 0..=(module_size - pattern.len()) {
        if !pattern
            .iter()
            .enumerate()
            .all(|(index, expected)| pattern_byte_matches(module_bytes[offset + index], *expected))
        {
            continue;
        }

        let call_addr = module_base + offset;
        let Some(target_addr) = relative_call_target(call_addr) else {
            continue;
        };

        if (module_base..module_end).contains(&target_addr) {
            return Some(target_addr);
        }
    }

    None
}

unsafe fn verify_hook_fallback_target(
    module_base: usize,
    fallback_rva: usize,
    hook_offset: usize,
    pattern: &[PatternByte],
) -> Option<usize> {
    let target_addr = add_offset(module_base, fallback_rva)?;
    let pattern_addr = target_addr.checked_sub(hook_offset)?;
    pattern_matches(pattern_addr, pattern).then_some(target_addr)
}

unsafe fn module_size(module_base: usize) -> Option<usize> {
    let pe_header_offset = read_u32(add_offset(module_base, PE_LFANEW_OFFSET)?)? as usize;
    let pe_header = add_offset(module_base, pe_header_offset)?;
    read_u32(add_offset(pe_header, PE_SIZE_OF_IMAGE_OFFSET)?)?
        .try_into()
        .ok()
}

unsafe fn find_pattern(
    module_base: usize,
    module_size: usize,
    pattern: &[PatternByte],
) -> Option<usize> {
    if pattern.is_empty() || module_size < pattern.len() {
        return None;
    }

    let module_bytes = std::slice::from_raw_parts(module_base as *const u8, module_size);
    for offset in 0..=(module_size - pattern.len()) {
        if pattern
            .iter()
            .enumerate()
            .all(|(index, expected)| pattern_byte_matches(module_bytes[offset + index], *expected))
        {
            return Some(module_base + offset);
        }
    }

    None
}

unsafe fn relative_call_target(call_addr: usize) -> Option<usize> {
    let relative = read_memory::<i32>(call_addr.checked_add(1)?)? as isize;
    let next_instruction = call_addr.checked_add(5)? as isize;
    let target_addr = next_instruction.checked_add(relative)?;

    (target_addr > 0).then_some(target_addr as usize)
}

unsafe fn pattern_matches(addr: usize, pattern: &[PatternByte]) -> bool {
    pattern
        .iter()
        .enumerate()
        .all(|(index, expected)| pattern_byte_matches(*((addr + index) as *const u8), *expected))
}

fn pattern_byte_matches(actual: u8, expected: PatternByte) -> bool {
    match expected {
        PatternByte::Exact(byte) => actual == byte,
        PatternByte::Any => true,
    }
}

#[cfg(all(test, target_arch = "x86"))]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{VirtualFree, MEM_RELEASE};

    unsafe fn executable(bytes: &[u8]) -> usize {
        let addr = allocate_executable_block(bytes.len()).unwrap();
        ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
        addr
    }

    fn inline_string(text: &str) -> MsvcString {
        assert!(text.len() <= 15);
        let mut value: MsvcString = unsafe { std::mem::zeroed() };
        value.storage[..text.len()].copy_from_slice(text.as_bytes());
        value.length = text.len() as u32;
        value.capacity = 15;
        value
    }

    #[test]
    fn checked_song_lookup_reads_title_artist_and_chart_levels_without_game_calls() {
        unsafe {
            let mut head = [0u32; 5];
            let mut node = vec![0u32; (0x14 + std::mem::size_of::<MusicData>()) / 4];
            let head_addr = head.as_mut_ptr() as usize;
            let node_addr = node.as_mut_ptr() as usize;
            ptr::write_unaligned((head_addr + 4) as *mut u32, node_addr as u32);
            *((head_addr + 0x0D) as *mut u8) = 1;
            node[0] = head_addr as u32;
            node[2] = head_addr as u32;
            node[4] = 3029;
            let database = [head_addr as u32, 1];
            let db = database.as_ptr() as usize;
            let mut charts = [0u32; 5 * CHART_RECORD_SIZE / 4];
            for (i, (whole, fraction)) in [(3, 0), (7, 50), (10, 70), (13, 99), (0, 0)]
                .into_iter()
                .enumerate()
            {
                charts[i * 16 + 7] = whole;
                charts[i * 16 + 8] = fraction;
            }
            let mut music: MusicData = std::mem::zeroed();
            music.name.data = inline_string("Song 3029");
            music.artist_name.str_value = inline_string("Test Artist");
            music.fumens = StdVector {
                first: charts.as_ptr() as u32,
                last: (charts.as_ptr() as usize + std::mem::size_of_val(&charts)) as u32,
                end: (charts.as_ptr() as usize + std::mem::size_of_val(&charts)) as u32,
            };
            ptr::write_unaligned((node_addr + 0x14) as *mut MusicData, music);
            assert_eq!(find_music_node(db, 3029), Some((head_addr, node_addr)));
            assert_eq!(find_music_node(db, 3030), None);
            assert_eq!(find_music_node(db, 3028), None);
            let song = read_song_from_database(db, 3029).unwrap();
            assert_eq!(song.title, "Song 3029");
            assert_eq!(song.artist, "Test Artist");
            assert_eq!(
                song.chart_levels,
                [
                    Some("3.0".into()),
                    Some("7.5".into()),
                    Some("10.7".into()),
                    Some("13.99".into()),
                    None
                ]
            );
            // Child cycles are bounded, including malformed non-sentinel nodes.
            node[2] = node_addr as u32;
            assert_eq!(find_music_node(db, 4000), None);
            node[0] = 3029; // The old ABI bug: numeric ID used as an address.
            assert_eq!(find_music_node(db, 1), None);
        }
    }

    #[test]
    fn invalid_song_memory_and_chart_vectors_degrade_to_missing_metadata() {
        unsafe {
            assert!(read_song_from_database(3029, 3029).is_none());
            assert_eq!(find_music_node(3029, 3029), None);
            assert_eq!(find_music_node(0, 3029), None);
            let mut music: MusicData = std::mem::zeroed();
            music.name.data = inline_string("Still playing");
            music.fumens = StdVector {
                first: 3029,
                last: 3029 + 0x40,
                end: 3029 + 0x40,
            };
            let song = song_from_music_data(3029, &music).unwrap();
            assert_eq!(song.title, "Still playing");
            assert!(song.chart_levels.iter().all(Option::is_none));
            for vector in [
                StdVector {
                    first: 16,
                    last: 8,
                    end: 32,
                },
                StdVector {
                    first: 16,
                    last: 80,
                    end: 32,
                },
                StdVector {
                    first: 16,
                    last: 17,
                    end: 32,
                },
                StdVector {
                    first: 16,
                    last: 16 + 0x40 * 10000,
                    end: u32::MAX,
                },
            ] {
                assert!(read_chart_levels(&vector).iter().all(Option::is_none));
            }
            music.name.data.length = u32::MAX;
            assert!(song_from_music_data(3029, &music).is_none());
            let image = [0xCCu8; 256];
            let base = image.as_ptr() as usize;
            assert_eq!(resolve_music_owner_addr(base, image.len(), base), None);
            assert_eq!(follow_game_thunks(base, image.len(), 3029), None);
        }
    }

    #[test]
    fn overlapping_signatures_are_resolved_before_runtime_installation() {
        const SONG: HookConfig = HookConfig {
            name: "song fixture",
            targets: &[HookTargetConfig {
                hook_offset: 0x3B,
                overwrite_len: 6,
                fallback_rva: 0x43B,
                pattern: MATE_SELECTION_COPY_PATTERN,
            }],
            callback: song_id_hook_callback,
        };
        const DIFFICULTY: HookConfig = HookConfig {
            name: "difficulty fixture",
            targets: &[HookTargetConfig {
                hook_offset: 0x41,
                overwrite_len: 6,
                fallback_rva: 0x441,
                pattern: MATE_SELECTION_COPY_PATTERN,
            }],
            callback: difficulty_hook_callback,
        };
        unsafe {
            let base = allocate_executable_block(4096).unwrap();
            ptr::write_unaligned((base + 0x3C) as *mut u32, 0x80);
            ptr::write_unaligned((base + 0xD0) as *mut u32, 4096);
            for (index, byte) in MATE_SELECTION_COPY_PATTERN.iter().enumerate() {
                if let PatternByte::Exact(byte) = byte {
                    *((base + 0x400 + index) as *mut u8) = *byte;
                }
            }
            let mut targets = resolve_hook_targets(base, &[&SONG, &DIFFICULTY]).into_iter();
            let song_state = HookState::new();
            let difficulty_state = HookState::new();
            let song = install_runtime_hook(&song_state, &SONG, targets.next().unwrap());
            assert!(song.error.is_none());
            // This reproduces the failure in the old sequential installer.
            assert!(resolve_hook_target(base, &DIFFICULTY).is_none());
            let difficulty =
                install_runtime_hook(&difficulty_state, &DIFFICULTY, targets.next().unwrap());
            assert!(
                difficulty.error.is_none(),
                "prepared difficulty hook must survive the earlier patch"
            );
            assert_eq!(*((base + 0x43B) as *const u8), 0xE9);
            assert_eq!(*((base + 0x441) as *const u8), 0xE9);
            for state in [&song_state, &difficulty_state] {
                for address in [
                    state.trampoline.load(Ordering::Relaxed),
                    state.stub.load(Ordering::Relaxed),
                ] {
                    assert_ne!(VirtualFree(address as *mut c_void, 0, MEM_RELEASE), 0);
                }
            }
            assert_ne!(VirtualFree(base as *mut c_void, 0, MEM_RELEASE), 0);
        }
    }

    #[test]
    fn detour_preserves_flags_for_game_comparisons() {
        unsafe {
            // XOR sets ZF, MOV is the detoured instruction, SETZ consumes ZF.
            let code = executable(&[
                0x31, 0xC0, 0xB9, 0x78, 0x56, 0x34, 0x12, 0x0F, 0x94, 0xC0, 0xC3,
            ]);
            let function: unsafe extern "C" fn() -> u32 = std::mem::transmute(code);
            assert_eq!(function(), 1);
            // OR EAX,1 clears ZF; RET 4 matches the hook callback's stdcall ABI.
            let callback_code = executable(&[0x83, 0xC8, 0x01, 0xC2, 0x04, 0x00]);
            let callback = std::mem::transmute::<
                usize,
                unsafe extern "system" fn(*const PushadRegisters),
            >(callback_code);
            let trampoline = create_trampoline(code + 2, 5).unwrap();
            let stub = create_hook_stub(trampoline, callback).unwrap();
            patch_hook_target(code + 2, 5, stub).unwrap();
            assert_eq!(
                function(),
                1,
                "hook callback must not change CMP/SETcc flags"
            );
            for address in [code, callback_code, trampoline, stub] {
                assert_ne!(VirtualFree(address as *mut c_void, 0, MEM_RELEASE), 0);
            }
        }
    }

    #[test]
    fn mate_copy_detours_capture_id_and_partial_al_without_corrupting_copy() {
        unsafe {
            // Mate helper's real instruction sequence from its song-ID load on.
            let mut bytes = vec![0x8B, 0x54, 0x24, 0x04, 0x8B, 0x42, 0x10];
            for byte in &MATE_SELECTION_COPY_PATTERN[0x3B..] {
                match byte {
                    PatternByte::Exact(b) => bytes.push(*b),
                    PatternByte::Any => panic!("fixture must be exact"),
                }
            }
            let code = executable(&bytes);
            let song_trampoline = create_trampoline(code + 7, 6).unwrap();
            let song_stub = create_hook_stub(song_trampoline, song_id_hook_callback).unwrap();
            patch_hook_target(code + 7, 6, song_stub).unwrap();
            let difficulty_trampoline = create_trampoline(code + 13, 6).unwrap();
            let difficulty_stub =
                create_hook_stub(difficulty_trampoline, difficulty_hook_callback).unwrap();
            patch_hook_target(code + 13, 6, difficulty_stub).unwrap();
            let function: unsafe extern "thiscall" fn(*mut u8, *const u8) -> *mut u8 =
                std::mem::transmute(code);
            let mut source = [0u8; 36];
            source[16..20].copy_from_slice(&0x123456i32.to_le_bytes());
            source[20] = 4;
            source[24..36].copy_from_slice(&[11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22]);
            let mut destination = [0u8; 36];
            assert_eq!(
                function(destination.as_mut_ptr(), source.as_ptr()),
                destination.as_mut_ptr()
            );
            assert_eq!(&destination[16..], &source[16..]);
            assert_eq!(current_hooked_song_id(), Some(0x123456));
            assert_eq!(current_hooked_difficulty(), Some(4));
            for address in [
                code,
                song_trampoline,
                song_stub,
                difficulty_trampoline,
                difficulty_stub,
            ] {
                assert_ne!(VirtualFree(address as *mut c_void, 0, MEM_RELEASE), 0);
            }
        }
    }

    #[test]
    fn live_play_state_uses_relocated_store_operand_and_checks_bounds() {
        unsafe {
            let base = allocate_executable_block(4096).unwrap();
            let variable = base + 128;
            *(base as *mut u8) = 0x89;
            *((base + 1) as *mut u8) = 0x1D;
            ptr::write_unaligned((base + 2) as *mut u32, variable as u32);
            *(variable as *mut i32) = 2;
            let resolved = play_state_addr_from_trampoline(base, base, 4096).unwrap();
            assert_eq!(resolved, variable);
            assert_eq!(read_i32(resolved).and_then(decode_play_state), Some(true));
            *(variable as *mut i32) = 3;
            assert_eq!(read_i32(resolved).and_then(decode_play_state), Some(false));
            assert!(play_state_addr_from_trampoline(base, base + 256, 4096).is_none());
            *(base as *mut u8) = 0xE9;
            assert!(play_state_addr_from_trampoline(base, base, 4096).is_none());
            assert!(play_state_addr_from_trampoline(0, base, 4096).is_none());
            assert_ne!(VirtualFree(base as *mut c_void, 0, MEM_RELEASE), 0);
        }
    }

    #[test]
    #[ignore = "set CHUNIRICHPRESENCE_TEST_GAME and CHUNIRICHPRESENCE_TEST_BUILD to local game files"]
    fn hook_targets_resolve_in_real_executable_without_running_game() {
        let raw =
            std::fs::read(std::env::var_os("CHUNIRICHPRESENCE_TEST_GAME").expect("game path"))
                .unwrap();
        let u16_at = |o| u16::from_le_bytes(raw[o..o + 2].try_into().unwrap()) as usize;
        let u32_at = |o| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap()) as usize;
        let pe = u32_at(0x3c);
        assert_eq!(&raw[pe..pe + 4], b"PE\0\0");
        let mut image = vec![0u8; u32_at(pe + 0x50)];
        let headers = u32_at(pe + 0x54);
        image[..headers].copy_from_slice(&raw[..headers]);
        let sections = pe + 24 + u16_at(pe + 20);
        for i in 0..u16_at(pe + 6) {
            let section = sections + 40 * i;
            let (address, size, file) = (
                u32_at(section + 12),
                u32_at(section + 16),
                u32_at(section + 20),
            );
            image[address..address + size].copy_from_slice(&raw[file..file + size]);
        }
        let expected: [usize; 5] = match std::env::var("CHUNIRICHPRESENCE_TEST_BUILD")
            .unwrap()
            .as_str()
        {
            "mate" => [0x89B23B, 0x89B241, 0x72241D, 0xFB378E, 0xFB509C],
            "xversex" => [0x877C03, 0x877C0A, 0x70A0ED, 0xF7EFEE, 0xF808FC],
            other => panic!("unknown test build: {other}"),
        };
        let base = image.as_ptr() as usize;
        let configs = [
            &SONG_ID_HOOK,
            &DIFFICULTY_HOOK,
            &PLAYER_RATING_HOOK,
            &PLAY_STATE_ENTER_HOOK,
            &PLAY_STATE_EXIT_HOOK,
        ];
        let targets = unsafe { resolve_hook_targets(base, &configs) };
        for ((config, resolved), expected_rva) in configs.iter().zip(&targets).zip(expected) {
            let resolved = resolved.as_ref().expect(config.name);
            assert_eq!(resolved.addr - base, expected_rva, "{}", config.name);
            let target = config
                .targets
                .iter()
                .find(|target| unsafe {
                    pattern_matches(resolved.addr - target.hook_offset, target.pattern)
                })
                .unwrap();
            let hits = image
                .windows(target.pattern.len())
                .filter(|window| {
                    window
                        .iter()
                        .zip(target.pattern)
                        .all(|(actual, pattern)| pattern_byte_matches(*actual, *pattern))
                })
                .count();
            assert_eq!(
                hits, 1,
                "{} signature must be unique in executable",
                config.name
            );
        }
        // The supplied unprotected PEs strip relocations and run at their
        // preferred base. Rebase just the decoded owner operands for this byte
        // fixture; all calls/thunks remain PC-relative and are never executed.
        let preferred_base = u32_at(pe + 0x34);
        let owner_operands: Vec<_> = image.windows(MUSIC_OWNER_PATTERN.len()).enumerate()
            .filter(|(_, w)| w.iter().zip(MUSIC_OWNER_PATTERN)
                .all(|(b, p)| pattern_byte_matches(*b, *p)))
            .map(|(offset, _)| offset + 2).collect();
        for operand in owner_operands {
            let original = u32::from_le_bytes(image[operand..operand + 4].try_into().unwrap()) as usize;
            if (preferred_base..preferred_base + image.len()).contains(&original) {
                let relocated = (base + original - preferred_base) as u32;
                image[operand..operand + 4].copy_from_slice(&relocated.to_le_bytes());
            }
        }
        unsafe {
            let getter = find_relative_call_target(base, image.len(), GET_MUSIC_DATA_CALL_PATTERN).unwrap();
            let owner = resolve_music_owner_addr(base, image.len(), getter).expect("validated song database owner");
            assert!((base..base + image.len()).contains(&owner));
            if std::env::var("CHUNIRICHPRESENCE_TEST_BUILD").unwrap() == "mate" {
                assert_eq!(owner - base, 0x18A0E58);
            }
        }
        // Exercise the same prepared-target installation order as startup,
        // not just independent lookups in an unchanged executable image.
        for (config, target) in configs.into_iter().zip(targets) {
            let state = HookState::new();
            let status = install_runtime_hook(&state, config, target);
            assert!(
                status.error.is_none(),
                "{}: {:?}",
                config.name,
                status.error
            );
            unsafe {
                assert_eq!(*(status.target_addr.unwrap() as *const u8), 0xE9);
                for address in [
                    state.trampoline.load(Ordering::Relaxed),
                    state.stub.load(Ordering::Relaxed),
                ] {
                    assert_ne!(VirtualFree(address as *mut c_void, 0, MEM_RELEASE), 0);
                }
            }
        }
    }
}
