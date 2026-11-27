// What the Mac is playing, read through MediaRemote (NowPlaying.m).
#pragma once

/// Print what plays now as one JSON line on stdout. Only works inside a
/// process macOS lets read MediaRemote: /usr/bin/perl loads this library
/// and calls it (core/src/mac.rs).
void yoru_now_playing(void);
