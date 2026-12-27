#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>

@interface CGVirtualDisplayMode : NSObject
- (instancetype)initWithWidth:(unsigned int)width height:(unsigned int)height refreshRate:(double)refreshRate;
@end
@interface CGVirtualDisplaySettings : NSObject
@property (nonatomic, assign) unsigned int hiDPI;
@property (nonatomic, strong) NSArray *modes;
@end
@interface CGVirtualDisplayDescriptor : NSObject
@property (nonatomic, copy) NSString *name;
@property (nonatomic, assign) unsigned int maxPixelsWide;
@property (nonatomic, assign) unsigned int maxPixelsHigh;
@property (nonatomic, assign) CGSize sizeInMillimeters;
@property (nonatomic, assign) unsigned int vendorID;
@property (nonatomic, assign) unsigned int productID;
@property (nonatomic, assign) unsigned int serialNum;
@property (nonatomic, strong) dispatch_queue_t queue;
@end
@interface CGVirtualDisplay : NSObject
- (instancetype)initWithDescriptor:(CGVirtualDisplayDescriptor *)descriptor;
- (BOOL)applySettings:(CGVirtualDisplaySettings *)settings;
@end

static void printDisplays(const char *label) {
    CGDirectDisplayID ids[16]; uint32_t count = 0;
    CGGetOnlineDisplayList(16, ids, &count);
    printf("%s: %u displays:", label, count);
    for (uint32_t i = 0; i < count; i++) {
        CGRect b = CGDisplayBounds(ids[i]);
        printf(" [%u %gx%g @%gx%g]", ids[i], b.size.width, b.size.height, b.origin.x, b.origin.y);
    }
    printf("\n"); fflush(stdout);
}

int main(int argc, char **argv) {
    @autoreleasepool {
        int seconds = argc > 1 ? atoi(argv[1]) : 5;
        printDisplays("before");
        CGVirtualDisplayDescriptor *desc = [[CGVirtualDisplayDescriptor alloc] init];
        desc.name = @"SkyDrive Test Display";
        desc.maxPixelsWide = 1920;
        desc.maxPixelsHigh = 1080;
        desc.sizeInMillimeters = CGSizeMake(500, 300);
        desc.vendorID = 0x1234;
        desc.productID = 0x5678;
        desc.serialNum = 42;
        desc.queue = dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_HIGH, 0);
        CGVirtualDisplay *display = [[CGVirtualDisplay alloc] initWithDescriptor:desc];
        if (!display) { printf("init failed\n"); return 1; }
        CGVirtualDisplaySettings *settings = [[CGVirtualDisplaySettings alloc] init];
        settings.hiDPI = 0;
        CGVirtualDisplayMode *mode = [[CGVirtualDisplayMode alloc] initWithWidth:1600 height:900 refreshRate:60.0];
        settings.modes = @[mode];
        BOOL ok = [display applySettings:settings];
        printf("applySettings=%d\n", ok); fflush(stdout);
        sleep(1);
        printDisplays("after");
        sleep(seconds);
        printDisplays("end");
    }
    return 0;
}
