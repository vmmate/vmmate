/* SPDX-License-Identifier: LGPL-2.1-or-later
 * Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors
 *
 * This library is free software; you can redistribute it and/or modify it under the terms of the
 * GNU Lesser General Public License as published by the Free Software Foundation; either version
 * 2.1 of the License, or (at your option) any later version. It is distributed in the hope that
 * it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Lesser General Public License
 * (COPYING.LIB in the engine source drop) for more details.
 */
/*
 * Decoder gate helper for vmmate's LGPL FFmpeg subset (engine/media/ffmpeg/decoder-gate.sh):
 * dlopen()s libavcodec.61.dylib without any FFmpeg header and checks that the compiled decoders
 * are exactly the allowed set, none of the retired WMV3/VC-1/MSS2 codecs has a decoder, and no
 * VC-1 parser is registered.
 */
#include <dlfcn.h>
#include <stdio.h>
#include <string.h>

/* First field of FFmpeg's AVCodec and AVCodecDescriptor (stable public ABI). */
struct AVCodec {
    const char *name;
};

struct AVCodecDescriptor {
    int id;
};

typedef const struct AVCodec *(*fn_codec_iterate)(void **opaque);
typedef int (*fn_codec_is_decoder)(const struct AVCodec *codec);
typedef const struct AVCodec *(*fn_find_decoder_by_name)(const char *name);
typedef const struct AVCodec *(*fn_find_decoder)(int id);
typedef const struct AVCodecDescriptor *(*fn_descriptor_get_by_name)(const char *name);
typedef void *(*fn_parser_init)(int codec_id);

static int load_sym(void *h, const char *name, void *out)
{
    void *p = dlsym(h, name);
    if (!p) {
        fprintf(stderr, "decoder gate: missing symbol %s\n", name);
        return 0;
    }
    memcpy(out, &p, sizeof(p));
    return 1;
}

int main(int argc, char **argv)
{
    /* Sorted exact allowed decoder set (h263 is selected by mpeg4). */
    static const char *const allowed[] = {
        "h263", "mpeg4", "wmalossless", "wmapro", "wmav1", "wmav2", "wmv1", "wmv2"
    };
    static const char *const forbidden[] = {
        "wmv3", "vc1", "wmv3image", "vc1image", "mss2"
    };
    enum { N_ALLOWED = sizeof(allowed) / sizeof(allowed[0]) };
    enum { N_FORBIDDEN = sizeof(forbidden) / sizeof(forbidden[0]) };
    int seen[N_ALLOWED] = { 0 };
    void *h;
    fn_codec_iterate av_codec_iterate = NULL;
    fn_codec_is_decoder av_codec_is_decoder = NULL;
    fn_find_decoder_by_name avcodec_find_decoder_by_name = NULL;
    fn_find_decoder avcodec_find_decoder = NULL;
    fn_descriptor_get_by_name avcodec_descriptor_get_by_name = NULL;
    fn_parser_init av_parser_init = NULL;
    void *opaque = NULL;
    const struct AVCodec *c;
    int bad = 0, vc1_found = 0, vc1_id = 0;
    int i;

    if (argc != 2) {
        fprintf(stderr, "usage: decoder_gate <libavcodec.61.dylib>\n");
        return 2;
    }

    h = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!h) {
        fprintf(stderr, "decoder gate: dlopen(%s): %s\n", argv[1], dlerror());
        return 1;
    }

    if (!load_sym(h, "av_codec_iterate", &av_codec_iterate) ||
        !load_sym(h, "av_codec_is_decoder", &av_codec_is_decoder) ||
        !load_sym(h, "avcodec_find_decoder_by_name", &avcodec_find_decoder_by_name) ||
        !load_sym(h, "avcodec_find_decoder", &avcodec_find_decoder) ||
        !load_sym(h, "avcodec_descriptor_get_by_name", &avcodec_descriptor_get_by_name) ||
        !load_sym(h, "av_parser_init", &av_parser_init)) {
        dlclose(h);
        return 1;
    }

    while ((c = av_codec_iterate(&opaque)) != NULL) {
        int match = -1;
        if (!av_codec_is_decoder(c))
            continue;
        if (!c->name) {
            fprintf(stderr, "decoder gate: decoder with NULL name\n");
            bad = 1;
            continue;
        }
        for (i = 0; i < N_ALLOWED; i++) {
            if (strcmp(c->name, allowed[i]) == 0) {
                match = i;
                break;
            }
        }
        if (match < 0) {
            fprintf(stderr, "decoder gate: unexpected decoder %s\n", c->name);
            bad = 1;
        } else {
            seen[match]++;
        }
    }

    for (i = 0; i < N_ALLOWED; i++) {
        if (seen[i] == 0) {
            fprintf(stderr, "decoder gate: missing allowed decoder %s\n", allowed[i]);
            bad = 1;
        } else if (seen[i] > 1) {
            fprintf(stderr, "decoder gate: duplicate decoder %s (%d)\n", allowed[i], seen[i]);
            bad = 1;
        }
    }

    for (i = 0; i < N_FORBIDDEN; i++) {
        const struct AVCodecDescriptor *desc = avcodec_descriptor_get_by_name(forbidden[i]);
        if (!desc) {
            fprintf(stderr, "decoder gate: descriptor missing for %s\n", forbidden[i]);
            bad = 1;
            continue;
        }
        if (avcodec_find_decoder(desc->id) != NULL) {
            fprintf(stderr, "decoder gate: avcodec_find_decoder(%s=%d) is non-NULL\n",
                    forbidden[i], desc->id);
            bad = 1;
        }
        if (avcodec_find_decoder_by_name(forbidden[i]) != NULL) {
            fprintf(stderr, "decoder gate: avcodec_find_decoder_by_name(%s) is non-NULL\n",
                    forbidden[i]);
            bad = 1;
        }
        if (strcmp(forbidden[i], "vc1") == 0) {
            vc1_found = 1;
            vc1_id = desc->id;
        }
    }

    if (vc1_found && av_parser_init(vc1_id) != NULL) {
        fprintf(stderr, "decoder gate: av_parser_init(vc1=%d) is non-NULL\n", vc1_id);
        bad = 1;
    }

    dlclose(h);
    if (bad)
        return 1;

    printf("decoder gate ok: %d decoders (", N_ALLOWED);
    for (i = 0; i < N_ALLOWED; i++)
        printf("%s%s", i ? " " : "", allowed[i]);
    printf(")\n");
    return 0;
}
