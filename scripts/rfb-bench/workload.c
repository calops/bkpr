/* Space advances the upper pixel marker. F8 toggles 30 Hz full-frame motion;
 * the lower marker identifies the source frame independently of input. */
#define _POSIX_C_SOURCE 200809L

#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/keysym.h>
#include <errno.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#define MARKER_CELL 16
#define MOTION_PERIOD_NS 33333333

static int64_t monotonic_ns(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
        perror("clock_gettime");
        exit(EXIT_FAILURE);
    }
    return (int64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

static void paint_marker(Display *display, Window window, GC gc, int y, unsigned value) {
    const unsigned long colors[] = {0x2146d1, 0xeece35};
    for (unsigned bit = 0; bit < 8; ++bit) {
        XSetForeground(display, gc, colors[(value >> bit) & 1]);
        XFillRectangle(display, window, gc, MARKER_CELL * (bit + 1), y,
                       MARKER_CELL, MARKER_CELL);
    }
}

static void paint_scene(Display *display, Window window, GC gc, XImage *image,
                        unsigned frame, unsigned sequence) {
    for (unsigned y = 0; y < (unsigned)image->height; ++y) {
        uint32_t *row = (uint32_t *)(image->data + y * (size_t)image->bytes_per_line);
        for (unsigned x = 0; x < (unsigned)image->width; ++x) {
            unsigned tile = (x / 32 * 73 + y / 32 * 157 + frame * 11) & 255;
            unsigned grain = (x * 37 ^ y * 61 ^ frame * 131) & 255;
            unsigned r = 32 + ((tile + grain) & 127);
            unsigned g = 48 + ((tile * 3 + grain / 2) & 127);
            unsigned b = 64 + ((tile * 5 + grain / 4) & 127);
            row[x] = r << 16 | g << 8 | b;
        }
    }
    XPutImage(display, window, gc, image, 0, 0, 0, 0, image->width, image->height);
    paint_marker(display, window, gc, MARKER_CELL, sequence);
    paint_marker(display, window, gc, 2 * MARKER_CELL, frame);
}

int main(void) {
    Display *display = XOpenDisplay(NULL);
    if (!display) {
        fputs("Cannot open the private X11 display\n", stderr);
        return EXIT_FAILURE;
    }
    int screen = DefaultScreen(display);
    int width = DisplayWidth(display, screen);
    int height = DisplayHeight(display, screen);
    Visual *visual = DefaultVisual(display, screen);
    int depth = DefaultDepth(display, screen);
    if (width < MARKER_CELL * 10 || height < MARKER_CELL * 3 || depth != 24 ||
        visual->red_mask != 0xff0000 || visual->green_mask != 0xff00 ||
        visual->blue_mask != 0xff || ImageByteOrder(display) != LSBFirst) {
        fputs("Expected a little-endian 24-bit RGB private display with room for the marker\n", stderr);
        return EXIT_FAILURE;
    }
    XImage *image = XCreateImage(display, visual, depth, ZPixmap, 0, NULL, width, height, 32, 0);
    if (!image || image->bits_per_pixel != 32 ||
        !(image->data = calloc(height, image->bytes_per_line))) {
        fputs("Cannot allocate the X11 source frame\n", stderr);
        return EXIT_FAILURE;
    }
    XSetWindowAttributes attrs = {
        .override_redirect = True,
        .event_mask = ExposureMask | StructureNotifyMask | KeyPressMask | KeyReleaseMask |
                      ButtonPressMask | ButtonReleaseMask | ButtonMotionMask,
    };
    Window window = XCreateWindow(display, RootWindow(display, screen), 0, 0, width, height,
                                  0, depth, InputOutput, visual, CWOverrideRedirect | CWEventMask,
                                  &attrs);
    XStoreName(display, window, "Bkpr RFB workload");
    GC gc = XCreateGC(display, window, 0, NULL);
    XMapRaised(display, window);
    XEvent event;
    do {
        XNextEvent(display, &event);
    } while (event.type != MapNotify);
    XSetInputFocus(display, window, RevertToPointerRoot, CurrentTime);

    unsigned sequence = 0;
    unsigned frame = 0;
    int64_t deadline = 0;
    paint_scene(display, window, gc, image, frame, sequence);
    XSync(display, False);
    setvbuf(stdout, NULL, _IOLBF, 0);
    printf("{\"event\":\"ready\",\"width\":%d,\"height\":%d}\n", width, height);
    struct pollfd fd = {.fd = ConnectionNumber(display), .events = POLLIN};

    for (;;) {
        while (XPending(display)) {
            XNextEvent(display, &event);
            int64_t received = monotonic_ns();
            switch (event.type) {
            case Expose:
                if (event.xexpose.count == 0)
                    paint_scene(display, window, gc, image, frame, sequence);
                break;
            case KeyPress:
            case KeyRelease: {
                KeySym key = XLookupKeysym(&event.xkey, 0);
                if (event.type == KeyPress && key == XK_F8)
                    deadline = deadline ? 0 : received;
                if (event.type == KeyPress && key == XK_space)
                    paint_marker(display, window, gc, MARKER_CELL, ++sequence);
                XFlush(display);
                printf("{\"event\":\"key\",\"ns\":%lld,\"down\":%d,\"keysym\":%lu,"
                       "\"state\":%u,\"sequence\":%u}\n", (long long)received,
                       event.type == KeyPress, key, event.xkey.state, sequence);
                break;
            }
            case ButtonPress:
            case ButtonRelease:
                printf("{\"event\":\"button\",\"ns\":%lld,\"down\":%d,\"button\":%u,"
                       "\"x\":%d,\"y\":%d,\"state\":%u}\n", (long long)received,
                       event.type == ButtonPress, event.xbutton.button, event.xbutton.x,
                       event.xbutton.y, event.xbutton.state);
                break;
            case MotionNotify:
                printf("{\"event\":\"drag\",\"ns\":%lld,\"x\":%d,\"y\":%d,\"state\":%u}\n",
                       (long long)received, event.xmotion.x, event.xmotion.y, event.xmotion.state);
                break;
            }
        }
        int timeout = -1;
        if (deadline) {
            int64_t now = monotonic_ns();
            if (now >= deadline) {
                paint_scene(display, window, gc, image, ++frame, sequence);
                XFlush(display);
                deadline += MOTION_PERIOD_NS;
                if (deadline <= now)
                    deadline = now + MOTION_PERIOD_NS;
            }
            timeout = (int)((deadline - now + 999999) / 1000000);
        }
        if (poll(&fd, 1, timeout) < 0 && errno != EINTR) {
            perror("poll X11 events");
            return EXIT_FAILURE;
        }
    }
}
