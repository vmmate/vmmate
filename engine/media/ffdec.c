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
 * The WMV1/WMV2/MPEG-4 Part 2/WMA decoders of vmmate's FFmpeg subset (docs/designs/mfplat-rust.md
 * §9.3, docs/designs/codecs-fill2.md), behind one C entry, vmmate_ffdec_call: part of
 * winedmo_ffmpeg.so (LGPL glue linking the LGPL subset), reached from vmmmedia.so's unix-call table
 * (the FFDEC call codes) for vmmate's WMV/WMA/MPEG-4 decoder classes. Only the subset's decoders
 * exist (wmv1/2, mpeg4, wmav1/2, wmapro, wmalossless); every size that comes from the caller
 * or the stream is bounded here before FFmpeg or a copy sees it.
 *
 * The structures are made of 32- and 64-bit fields with pointers widened to 64 bits, the same for
 * 64-bit and WoW64 callers (as crates/vmmate-media/src/abi.rs; ffdec_abi.h is their one definition).
 */
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavutil/channel_layout.h>
#include <libavutil/frame.h>
#include <libavutil/opt.h>
#include <libswresample/swresample.h>

#include "ffdec_abi.h"

#define MAX_DIM      8192
#define MAX_PACKET   (16u << 20)
#define MAX_EXTRA    (64u << 10)
#define MAX_CHANNELS 8

#define FFDEC_MAGIC 0x76666463u /* 'vffd': a handle of this module, checked on every call */
#define MAX_BLOCK_ALIGN (1u << 20)

struct ffdec
{
    uint32_t magic;
    AVCodecContext *ctx;
    AVFrame *frame;      /* the decoded frame waiting for POP, when held */
    int held;
    int audio, out_float, out_channels;
    SwrContext *swr;     /* audio: any decoder sample format to interleaved s16/f32 */
    AVChannelLayout swr_layout; /* what swr was set up for (a frame that differs remakes it) */
    int swr_format, swr_rate;
};

static enum AVCodecID codec_id( uint32_t codec )
{
    switch (codec)
    {
    case FFDEC_WMV1: return AV_CODEC_ID_WMV1;
    case FFDEC_WMV2: return AV_CODEC_ID_WMV2;
    case FFDEC_MPEG4: return AV_CODEC_ID_MPEG4;
    case FFDEC_WMAV1: return AV_CODEC_ID_WMAV1;
    case FFDEC_WMAV2: return AV_CODEC_ID_WMAV2;
    case FFDEC_WMAPRO: return AV_CODEC_ID_WMAPRO;
    case FFDEC_WMALOSSLESS: return AV_CODEC_ID_WMALOSSLESS;
    default: return AV_CODEC_ID_NONE;
    }
}

static void ffdec_free( struct ffdec *d )
{
    if (!d) return;
    d->magic = 0;
    av_frame_free( &d->frame );
    swr_free( &d->swr );
    av_channel_layout_uninit( &d->swr_layout );
    avcodec_free_context( &d->ctx );
    free( d );
}

static int32_t ffdec_create( struct ffdec_create *c, uint64_t *handle )
{
    enum AVCodecID id = codec_id( c->codec );
    const AVCodec *codec;
    struct ffdec *d;

    *handle = 0;
    if (c->version != FFDEC_VERSION || c->extra_len > MAX_EXTRA ||
        (c->extra_len && !c->extra))
        return FFDEC_E_ARGS;
    if (id == AV_CODEC_ID_NONE || !(codec = avcodec_find_decoder( id ))) return FFDEC_E_UNSUPPORTED;
    if (!(d = calloc( 1, sizeof(*d) ))) return FFDEC_E_BACKEND;
    d->magic = FFDEC_MAGIC;
    d->audio = c->codec >= FFDEC_WMAV1;
    if (d->audio)
    {
        if (!c->channels || c->channels > MAX_CHANNELS || !c->rate || c->rate > 192000 ||
            !c->block_align || c->block_align > MAX_BLOCK_ALIGN || c->bitrate > INT32_MAX ||
            (c->out_channels != 1 && c->out_channels != 2 && c->out_channels != c->channels))
            goto args;
        d->out_float = !!c->out_float;
        d->out_channels = c->out_channels;
    }
    else if (!c->width || !c->height || c->width > MAX_DIM || c->height > MAX_DIM)
        goto args;
    if (!(d->ctx = avcodec_alloc_context3( codec )) || !(d->frame = av_frame_alloc())) goto backend;
    if (d->audio)
    {
        av_channel_layout_default( &d->ctx->ch_layout, c->channels );
        d->ctx->sample_rate = c->rate;
        d->ctx->block_align = c->block_align;
        d->ctx->bit_rate = c->bitrate;
    }
    else
    {
        d->ctx->width = c->width;
        d->ctx->height = c->height;
    }
    if (c->extra_len)
    {
        if (!(d->ctx->extradata = av_mallocz( c->extra_len + AV_INPUT_BUFFER_PADDING_SIZE ))) goto backend;
        memcpy( d->ctx->extradata, (const void *)(uintptr_t)c->extra, c->extra_len );
        d->ctx->extradata_size = c->extra_len;
    }
    d->ctx->thread_count = 1;
    d->ctx->pkt_timebase = (AVRational){ 1, 10000000 };
    if (avcodec_open2( d->ctx, codec, NULL ) < 0) { ffdec_free( d ); return FFDEC_E_UNSUPPORTED; }
    *handle = (uint64_t)(uintptr_t)d;
    return FFDEC_OK;
args:
    ffdec_free( d );
    return FFDEC_E_ARGS;
backend:
    ffdec_free( d );
    return FFDEC_E_BACKEND;
}

static int32_t ffdec_push( struct ffdec *d, const struct ffdec_push *p )
{
    AVPacket *pkt;
    int ret;

    if (p->len > MAX_PACKET || (p->len && !p->data)) return FFDEC_E_ARGS;
    if (!(pkt = av_packet_alloc())) return FFDEC_E_BACKEND;
    /* FFmpeg's decoders read up to AV_INPUT_BUFFER_PADDING_SIZE past the data: a padded copy */
    if (av_new_packet( pkt, p->len ) < 0) { av_packet_free( &pkt ); return FFDEC_E_BACKEND; }
    if (p->len) memcpy( pkt->data, (const void *)(uintptr_t)p->data, p->len );
    pkt->pts = p->has_pts ? p->pts : AV_NOPTS_VALUE;
    pkt->duration = p->has_pts && p->duration > 0 ? p->duration : 0;
    ret = avcodec_send_packet( d->ctx, pkt );
    av_packet_free( &pkt );
    if (ret == AVERROR(EAGAIN)) return FFDEC_E_FULL;
    return ret < 0 ? FFDEC_E_DATA : FFDEC_OK;
}

/* Takes the next decoded frame into d->frame (when none is held). */
static int ffdec_fetch( struct ffdec *d )
{
    int ret;

    if (d->held) return 1;
    ret = avcodec_receive_frame( d->ctx, d->frame );
    if (ret < 0) return 0;
    if (!d->audio && (d->frame->width <= 0 || d->frame->height <= 0 || d->frame->width > MAX_DIM ||
        d->frame->height > MAX_DIM || (d->frame->format != AV_PIX_FMT_YUV420P && d->frame->format != AV_PIX_FMT_YUVJ420P)))
    {
        av_frame_unref( d->frame );
        return 0;
    }
    if (d->audio && (d->frame->nb_samples <= 0 || d->frame->nb_samples > 65536 ||
        d->frame->ch_layout.nb_channels <= 0 || d->frame->ch_layout.nb_channels > MAX_CHANNELS))
    {
        av_frame_unref( d->frame );
        return 0;
    }
    d->held = 1;
    return 1;
}

static uint64_t audio_bytes( const struct ffdec *d )
{
    return (uint64_t)d->frame->nb_samples * d->out_channels * (d->out_float ? 4 : 2);
}

static int32_t ffdec_peek( struct ffdec *d, struct ffdec_peek *out )
{
    memset( out, 0, sizeof(*out) );
    if (!ffdec_fetch( d )) return FFDEC_OK;
    out->available = 1;
    out->has_pts = d->frame->pts != AV_NOPTS_VALUE;
    out->pts = out->has_pts ? d->frame->pts : 0;
    out->duration = out->has_pts && d->frame->duration > 0 ? d->frame->duration : 0;
    if (d->audio)
    {
        out->channels = d->out_channels;
        out->rate = d->frame->sample_rate;
        out->samples = d->frame->nb_samples;
        out->bytes = audio_bytes( d );
    }
    else
    {
        out->width = d->frame->width;
        out->height = d->frame->height;
        out->reorder = d->ctx->has_b_frames > 0;
        out->bytes = (uint64_t)d->frame->width * d->frame->height * 3 / 2;
    }
    return FFDEC_OK;
}

/* Writes the held YUV 4:2:0 frame as NV12, I420 or YV12 at `pitch` into rows of `rows`. */
static int32_t pop_video( struct ffdec *d, struct ffdec_pop *p )
{
    AVFrame *f = d->frame;
    uint8_t *dst = (uint8_t *)(uintptr_t)p->dst;
    uint32_t w = f->width, h = f->height, cw = (w + 1) / 2, ch = (h + 1) / 2, y, x;
    uint64_t pitch = p->pitch, rows = p->rows, need;

    if (pitch < w || rows < h || pitch > 4 * MAX_DIM || rows > MAX_DIM) return FFDEC_E_ARGS;
    /* chroma rows: NV12 writes 2*cw interleaved bytes per row, the planar layouts cw per half pitch */
    if (p->layout == FFDEC_NV12 ? pitch < 2 * (uint64_t)cw : pitch / 2 < cw) return FFDEC_E_ARGS;
    need = pitch * rows + (p->layout == FFDEC_NV12 ? pitch * ((rows + 1) / 2) : 2 * (pitch / 2) * ((rows + 1) / 2));
    if (p->dst_len < need || (p->layout != FFDEC_NV12 && p->layout != FFDEC_I420 && p->layout != FFDEC_YV12))
        return FFDEC_E_ARGS;
    for (y = 0; y < h; y++) memcpy( dst + y * pitch, f->data[0] + (size_t)y * f->linesize[0], w );
    if (p->layout == FFDEC_NV12)
    {
        uint8_t *uv = dst + pitch * rows;
        for (y = 0; y < ch; y++)
        {
            const uint8_t *u = f->data[1] + (size_t)y * f->linesize[1], *v = f->data[2] + (size_t)y * f->linesize[2];
            uint8_t *row = uv + y * pitch;
            for (x = 0; x < cw; x++) { row[2 * x] = u[x]; row[2 * x + 1] = v[x]; }
        }
    }
    else
    {
        uint64_t cpitch = pitch / 2;
        uint8_t *p1 = dst + pitch * rows, *p2 = p1 + cpitch * ((rows + 1) / 2);
        uint8_t *uplane = p->layout == FFDEC_I420 ? p1 : p2, *vplane = p->layout == FFDEC_I420 ? p2 : p1;
        for (y = 0; y < ch; y++)
        {
            memcpy( uplane + y * cpitch, f->data[1] + (size_t)y * f->linesize[1], cw );
            memcpy( vplane + y * cpitch, f->data[2] + (size_t)y * f->linesize[2], cw );
        }
    }
    p->written = need;
    return FFDEC_OK;
}

static int32_t pop_audio( struct ffdec *d, struct ffdec_pop *p )
{
    AVFrame *f = d->frame;
    uint64_t bytes = audio_bytes( d );
    uint8_t *out[1] = { (uint8_t *)(uintptr_t)p->dst };
    int n;

    if (p->dst_len < bytes) return FFDEC_E_ARGS;
    if (d->swr && (av_channel_layout_compare( &d->swr_layout, &f->ch_layout ) ||
                   d->swr_format != f->format || d->swr_rate != f->sample_rate))
        swr_free( &d->swr ); /* the stream's format changed: set up again */
    if (!d->swr)
    {
        AVChannelLayout out_layout;
        av_channel_layout_default( &out_layout, d->out_channels );
        if (swr_alloc_set_opts2( &d->swr, &out_layout, d->out_float ? AV_SAMPLE_FMT_FLT : AV_SAMPLE_FMT_S16,
                f->sample_rate, &f->ch_layout, f->format, f->sample_rate, 0, NULL ) < 0 || swr_init( d->swr ) < 0)
        {
            swr_free( &d->swr );
            return FFDEC_E_BACKEND;
        }
        av_channel_layout_uninit( &d->swr_layout );
        if (av_channel_layout_copy( &d->swr_layout, &f->ch_layout ) < 0)
        {
            swr_free( &d->swr );
            return FFDEC_E_BACKEND;
        }
        d->swr_format = f->format;
        d->swr_rate = f->sample_rate;
    }
    n = swr_convert( d->swr, out, f->nb_samples, (const uint8_t **)f->extended_data, f->nb_samples );
    if (n < 0) return FFDEC_E_BACKEND;
    p->written = (uint64_t)n * d->out_channels * (d->out_float ? 4 : 2);
    return FFDEC_OK;
}

static int32_t ffdec_pop( struct ffdec *d, struct ffdec_pop *p )
{
    int32_t st;

    p->written = 0;
    if (!ffdec_fetch( d )) return FFDEC_E_NO_FRAME;
    if (!p->dst) st = FFDEC_OK; /* drop */
    else st = d->audio ? pop_audio( d, p ) : pop_video( d, p );
    if (st == FFDEC_E_ARGS) return st; /* the caller may retry with a correct buffer */
    av_frame_unref( d->frame );
    d->held = 0;
    return st;
}

/* The one entry (vmmmedia.so's FFDEC codes). */
__attribute__((visibility("default"))) void vmmate_ffdec_call( struct ffdec_call *call )
{
    struct ffdec *d = (struct ffdec *)(uintptr_t)call->handle;

    if (call->code == FFDEC_CREATE)
    {
        call->status = call->params ? ffdec_create( (struct ffdec_create *)(uintptr_t)call->params, &call->handle ) : FFDEC_E_ARGS;
        return;
    }
    if (!d || d->magic != FFDEC_MAGIC) { call->status = FFDEC_E_ARGS; return; }
    switch (call->code)
    {
    case FFDEC_DESTROY:
        ffdec_free( d );
        call->handle = 0;
        call->status = FFDEC_OK;
        return;
    case FFDEC_PUSH:
        call->status = call->params ? ffdec_push( d, (const struct ffdec_push *)(uintptr_t)call->params ) : FFDEC_E_ARGS;
        return;
    case FFDEC_DRAIN:
        avcodec_send_packet( d->ctx, NULL ); /* end of stream: the decoder's remaining frames follow */
        call->status = FFDEC_OK;
        return;
    case FFDEC_FLUSH:
        avcodec_flush_buffers( d->ctx );
        av_frame_unref( d->frame );
        d->held = 0;
        call->status = FFDEC_OK;
        return;
    case FFDEC_PEEK:
        call->status = call->params ? ffdec_peek( d, (struct ffdec_peek *)(uintptr_t)call->params ) : FFDEC_E_ARGS;
        return;
    case FFDEC_POP:
        call->status = call->params ? ffdec_pop( d, (struct ffdec_pop *)(uintptr_t)call->params ) : FFDEC_E_ARGS;
        return;
    default:
        call->status = FFDEC_E_UNKNOWN;
    }
}
