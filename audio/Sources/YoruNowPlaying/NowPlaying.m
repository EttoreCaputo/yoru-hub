// What the Mac is playing (docs/assistant.md, The Mac): MediaRemote's now
// playing item, the one Control Center shows, whatever app plays it.
//
// Since macOS 15.4 only processes Apple entitles may read it, and Yoru isn't
// one. /usr/bin/perl is: Yoru Hub runs it with a few lines that load this
// library and call yoru_now_playing (the trick of ungive/mediaremote-adapter).
// Tried on macOS 27.2: read from perl it answers, read from Yoru it is empty.

#import <AppKit/AppKit.h>
#include <dlfcn.h>
#include <stdio.h>

#import "YoruNowPlaying.h"

typedef void (*GetInfo)(dispatch_queue_t, void (^)(CFDictionaryRef));
typedef void (*GetPlaying)(dispatch_queue_t, void (^)(Boolean));
typedef void (*GetClient)(dispatch_queue_t, void (^)(id));
typedef CFStringRef (*ClientBundle)(id);

/// Each MediaRemote call answers on a queue; two seconds at most.
static const int64_t WAIT_NS = 2 * NSEC_PER_SEC;

static void print_json(NSDictionary *object) {
    NSData *data = [NSJSONSerialization dataWithJSONObject:object options:NSJSONWritingSortedKeys error:nil];
    fwrite(data.bytes, 1, data.length, stdout);
    fputc('\n', stdout);
    fflush(stdout);
}

/// The app's name for a bundle id (Spotify for com.spotify.client).
static NSString *app_name(NSString *bundle) {
    NSURL *url = [[NSWorkspace sharedWorkspace] URLForApplicationWithBundleIdentifier:bundle];
    if (!url) return bundle;
    NSString *name = [[NSBundle bundleWithURL:url] objectForInfoDictionaryKey:@"CFBundleDisplayName"]
        ?: [[NSBundle bundleWithURL:url] objectForInfoDictionaryKey:@"CFBundleName"];
    return name ?: url.URLByDeletingPathExtension.lastPathComponent;
}

/// The app that plays: a browser rather than its WebKit helper.
static NSString *client_bundle(id client, ClientBundle bundle) {
    if ([client respondsToSelector:@selector(parentApplicationBundleIdentifier)]) {
        NSString *parent = [client performSelector:@selector(parentApplicationBundleIdentifier)];
        if (parent.length) return parent;
    }
    return (__bridge NSString *)bundle(client);
}

void yoru_now_playing(void) {
    @autoreleasepool {
        void *mr = dlopen("/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote", RTLD_NOW);
        GetInfo get_info = mr ? dlsym(mr, "MRMediaRemoteGetNowPlayingInfo") : NULL;
        GetPlaying get_playing = mr ? dlsym(mr, "MRMediaRemoteGetNowPlayingApplicationIsPlaying") : NULL;
        GetClient get_client = mr ? dlsym(mr, "MRMediaRemoteGetNowPlayingClient") : NULL;
        ClientBundle bundle = mr ? dlsym(mr, "MRNowPlayingClientGetBundleIdentifier") : NULL;
        if (!get_info || !get_playing) {
            print_json(@{@"error": @"MediaRemote isn't there"});
            return;
        }
        dispatch_queue_t queue = dispatch_queue_create("yoru.now-playing", DISPATCH_QUEUE_SERIAL);
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        __block NSDictionary *info = nil;
        __block BOOL playing = NO;
        __block NSString *app = nil;
        get_info(queue, ^(CFDictionaryRef r) {
            info = [(__bridge NSDictionary *)r copy];
            dispatch_semaphore_signal(done);
        });
        if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, WAIT_NS))) {
            print_json(@{@"error": @"MediaRemote didn't answer"});
            return;
        }
        get_playing(queue, ^(Boolean r) {
            playing = r;
            dispatch_semaphore_signal(done);
        });
        dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, WAIT_NS));
        if (get_client && bundle) {
            get_client(queue, ^(id client) {
                if (client) app = [client_bundle(client, bundle) copy];
                dispatch_semaphore_signal(done);
            });
            dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, WAIT_NS));
        }
        NSString *title = info[@"kMRMediaRemoteNowPlayingInfoTitle"];
        if (!title.length) {
            print_json(@{@"playing": @NO});
            return;
        }
        NSMutableDictionary *out = [@{@"playing": @(playing), @"title": title} mutableCopy];
        out[@"artist"] = info[@"kMRMediaRemoteNowPlayingInfoArtist"];
        out[@"album"] = info[@"kMRMediaRemoteNowPlayingInfoAlbum"];
        out[@"duration_s"] = info[@"kMRMediaRemoteNowPlayingInfoDuration"];
        // The position is as of `Timestamp`; moved on by the time since, if it plays.
        NSNumber *elapsed = info[@"kMRMediaRemoteNowPlayingInfoElapsedTime"];
        NSDate *at = info[@"kMRMediaRemoteNowPlayingInfoTimestamp"];
        double rate = [info[@"kMRMediaRemoteNowPlayingInfoPlaybackRate"] doubleValue];
        if (elapsed) {
            double now = elapsed.doubleValue + (playing && at ? -at.timeIntervalSinceNow * rate : 0);
            out[@"position_s"] = @(round(now));
        }
        if (app) {
            out[@"app_id"] = app;
            out[@"app"] = app_name(app);
        }
        print_json(out);
    }
}
