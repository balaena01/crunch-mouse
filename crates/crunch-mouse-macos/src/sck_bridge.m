// Private ARC bridge. No input APIs, display filters, permission prompts or image files.
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#import <mach/mach_time.h>
#import <math.h>
#import <stdint.h>

typedef struct {
    CVPixelBufferRef buffer;
    const uint8_t *bytes;
    size_t len;
    size_t stride;
    uint32_t width;
    uint32_t height;
} CMLockedFrame;

#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 140200
#import <ScreenCaptureKit/ScreenCaptureKit.h>

// Resolve classes and exported attachment keys lazily. Binaries built with the feature
// must still launch on older macOS releases where ScreenCaptureKit is unavailable.
static NSString *statusKey;
static NSString *timeKey;
static NSString *rectKey;

static NSString *attachmentKey(void *framework, const char *name) {
    NSString * __unsafe_unretained *key = (NSString * __unsafe_unretained *)dlsym(framework, name);
    return key ? *key : nil;
}

static BOOL loadFramework(void) {
    static dispatch_once_t once;
    static BOOL usable;
    dispatch_once(&once, ^{
        void *framework = dlopen("/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit",
                                 RTLD_LOCAL | RTLD_LAZY);
        if (!framework) return;
        statusKey = attachmentKey(framework, "SCStreamFrameInfoStatus");
        timeKey = attachmentKey(framework, "SCStreamFrameInfoDisplayTime");
        rectKey = attachmentKey(framework, "SCStreamFrameInfoContentRect");
        usable = statusKey && timeKey && rectKey && NSClassFromString(@"SCShareableContent")
            && NSClassFromString(@"SCContentFilter") && NSClassFromString(@"SCStreamConfiguration")
            && NSClassFromString(@"SCStream");
    });
    return usable;
}

API_AVAILABLE(macos(14.2))
@interface CrunchWindowStream : NSObject <SCStreamOutput, SCStreamDelegate> {
    NSCondition *_condition;
    dispatch_queue_t _control;
    dispatch_queue_t _samples;
    SCStream *_stream;
    CGWindowID _windowID;
    pid_t _pid;
    CGRect _rect;
    size_t _width, _height;
    BOOL _closed, _requested, _started;
    uint64_t _after;
    CVPixelBufferRef _frame;
}
- (instancetype)initWithID:(CGWindowID)wid pid:(pid_t)pid rect:(CGRect)rect;
- (void)stop;
- (CVPixelBufferRef)takeFrame:(uint32_t)timeoutMS CF_RETURNS_RETAINED;
@end

@implementation CrunchWindowStream
- (instancetype)initWithID:(CGWindowID)wid pid:(pid_t)pid rect:(CGRect)rect {
    self = [super init];
    if (self) {
        _condition = [NSCondition new];
        _control = dispatch_queue_create("mouse.sck.control", DISPATCH_QUEUE_SERIAL);
        _samples = dispatch_queue_create("mouse.sck.samples", DISPATCH_QUEUE_SERIAL);
        _windowID = wid;
        _pid = pid;
        _rect = rect;
    }
    return self;
}

- (void)stop {
    [_condition lock];
    _closed = YES;
    SCStream *stream = _stream;
    _stream = nil;
    if (_frame) {
        CVPixelBufferRelease(_frame);
        _frame = NULL;
    }
    [_condition broadcast];
    [_condition unlock];
    if (stream) {
        // The urgent stop path never waits for framework callbacks.
        dispatch_async(_control, ^{
            [stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:NULL];
            [stream stopCaptureWithCompletionHandler:nil];
        });
    }
}

- (BOOL)cancelled {
    [_condition lock];
    BOOL cancelled = _closed;
    [_condition unlock];
    return cancelled;
}

- (void)openWindow:(SCWindow *)window {
    if ([self cancelled] || !window || !window.isOnScreen || window.windowID != _windowID
        || window.owningApplication.processID != _pid || !CGRectEqualToRect(window.frame, _rect)
        || !CGPreflightScreenCaptureAccess()) {
        [self stop];
        return;
    }
    SCContentFilter *filter = [[NSClassFromString(@"SCContentFilter") alloc]
        initWithDesktopIndependentWindow:window];
    CGFloat scale = filter.pointPixelScale;
    CGFloat width = ceil(_rect.size.width * scale);
    CGFloat height = ceil(_rect.size.height * scale);
    if (!filter || !isfinite(scale) || scale <= 0 || scale > 4 || width < 1 || height < 1
        || width * height > 16 * 1024 * 1024) {
        [self stop];
        return;
    }
    SCStreamConfiguration *config = [NSClassFromString(@"SCStreamConfiguration") new];
    config.width = (size_t)width;
    config.height = (size_t)height;
    config.queueDepth = 3;
    config.pixelFormat = kCVPixelFormatType_32BGRA;
    config.minimumFrameInterval = CMTimeMake(1, 15);
    config.showsCursor = NO;
    config.capturesAudio = NO;
    config.ignoreShadowsSingleWindow = YES;
    config.includeChildWindows = NO;
    SCStream *stream = [[NSClassFromString(@"SCStream") alloc]
        initWithFilter:filter configuration:config delegate:self];
    if (!stream || ![stream addStreamOutput:self type:SCStreamOutputTypeScreen
                                sampleHandlerQueue:_samples error:NULL]) {
        [self stop];
        return;
    }
    [_condition lock];
    if (_closed) {
        [_condition unlock];
        [stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:NULL];
        return;
    }
    _width = config.width;
    _height = config.height;
    _stream = stream;
    [_condition unlock];
    __weak CrunchWindowStream *weakSelf = self;
    __weak SCStream *weakStream = stream;
    [stream startCaptureWithCompletionHandler:^(NSError *error) {
        CrunchWindowStream *owner = weakSelf;
        if (error) {
            [owner stop];
            return;
        }
        if (!owner || [owner cancelled]) [weakStream stopCaptureWithCompletionHandler:nil];
    }];
}

- (void)start {
    // Load the optional framework on the control queue, never under the pool lock.
    if ([self cancelled] || !loadFramework() || !CGPreflightScreenCaptureAccess() || [self cancelled]) {
        [self stop];
        return;
    }
    __weak CrunchWindowStream *weakSelf = self;
    [NSClassFromString(@"SCShareableContent")
        getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES
        completionHandler:^(SCShareableContent *content, NSError *error) {
            CrunchWindowStream *owner = weakSelf;
            if (!owner || [owner cancelled]) return;
            SCWindow *match = nil;
            if (!error) {
                for (SCWindow *w in content.windows) {
                    if (w.windowID == owner->_windowID) {
                        if (match) {
                            [owner stop];
                            return;
                        }
                        match = w;
                    }
                }
            }
            dispatch_async(owner->_control, ^{ [owner openWindow:match]; });
        }];
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    (void)error;
    [self stop];
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        if (type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)
            || !CMSampleBufferDataIsReady(sample)) return;
        [_condition lock];
        BOOL needed = !_closed && _requested && !_frame && _stream == stream;
        [_condition unlock];
        if (!needed) return;

        CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
        if (!attachments || CFArrayGetCount(attachments) != 1) return;
        NSDictionary *info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
        NSNumber *status = info[statusKey];
        NSNumber *when = info[timeKey];
        NSDictionary *contentRect = info[rectKey];
        if (![status isKindOfClass:[NSNumber class]] || status.integerValue != SCFrameStatusComplete
            || ![when isKindOfClass:[NSNumber class]]
            || ![contentRect isKindOfClass:[NSDictionary class]]) return;
        CGRect rect = CGRectZero;
        if (!CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)contentRect, &rect)
            || rect.origin.x != 0 || rect.origin.y != 0) return;
        CVPixelBufferRef pixels = CMSampleBufferGetImageBuffer(sample);
        if (!pixels || CVPixelBufferIsPlanar(pixels)
            || CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_32BGRA) return;

        [_condition lock];
        // Never reuse an old image to satisfy a later observation, including after a resize.
        if (!_closed && _stream == stream && _requested && !_frame
            && when.unsignedLongLongValue >= _after
            && CVPixelBufferGetWidth(pixels) == _width && CVPixelBufferGetHeight(pixels) == _height
            && ((rect.size.width == _width && rect.size.height == _height)
                || CGSizeEqualToSize(rect.size, _rect.size))) {
            _frame = CVPixelBufferRetain(pixels);
            [_condition signal];
        }
        [_condition unlock];
    }
}

- (CVPixelBufferRef)takeFrame:(uint32_t)timeoutMS {
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:timeoutMS / 1000.0];
    [_condition lock];
    if (_closed || _requested) {
        [_condition unlock];
        return NULL;
    }
    _requested = YES;
    _after = mach_absolute_time();
    if (!_started) {
        _started = YES;
        dispatch_async(_control, ^{ [self start]; });
    }
    while (!_closed && !_frame && [_condition waitUntilDate:until]) {}
    CVPixelBufferRef frame = _frame;
    _frame = NULL;
    _requested = NO;
    [_condition unlock];
    return frame;
}
@end
#endif

void *cm_sck_new(uint32_t wid, int32_t pid, int32_t x, int32_t y, int32_t w, int32_t h) {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 140200
    @autoreleasepool {
        if (@available(macOS 14.2, *)) {
            if (wid && pid > 0 && w > 0 && h > 0) {
                return (__bridge_retained void *)[[CrunchWindowStream alloc]
                    initWithID:wid pid:pid rect:CGRectMake(x, y, w, h)];
            }
        }
    }
#else
    (void)wid; (void)pid; (void)x; (void)y; (void)w; (void)h;
#endif
    return NULL;
}

int32_t cm_sck_read(void *handle, uint32_t timeoutMS, CMLockedFrame *result) {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 140200
    @autoreleasepool {
        if (@available(macOS 14.2, *)) {
            CrunchWindowStream *stream = (__bridge CrunchWindowStream *)handle;
            CVPixelBufferRef frame = [stream takeFrame:timeoutMS];
            if (!frame) return 0;
            if (CVPixelBufferLockBaseAddress(frame, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
                CVPixelBufferRelease(frame);
                return 0;
            }
            *result = (CMLockedFrame){
                frame, CVPixelBufferGetBaseAddress(frame), CVPixelBufferGetDataSize(frame),
                CVPixelBufferGetBytesPerRow(frame), (uint32_t)CVPixelBufferGetWidth(frame),
                (uint32_t)CVPixelBufferGetHeight(frame)
            };
            return 1;
        }
    }
#else
    (void)handle; (void)timeoutMS; (void)result;
#endif
    return 0;
}

void cm_sck_unlock(CMLockedFrame *frame) {
    CVPixelBufferUnlockBaseAddress(frame->buffer, kCVPixelBufferLock_ReadOnly);
    CVPixelBufferRelease(frame->buffer);
    frame->buffer = NULL;
}

void cm_sck_stop(void *handle) {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 140200
    @autoreleasepool {
        if (@available(macOS 14.2, *)) {
            [(__bridge CrunchWindowStream *)handle stop];
        }
    }
#else
    (void)handle;
#endif
}

void cm_sck_free(void *handle) {
    @autoreleasepool {
        cm_sck_stop(handle);
        (void)CFBridgingRelease(handle);
    }
}
