use std::{
    ffi::{CStr, c_char, c_int},
    fmt::{Display, Write},
    ptr,
};

use crate::{
    connection::{
        AppVersionQuad, AudioCallbacks, AudioEncryptionEnabled, AudioPacketDuration,
        EncryptionFeaturesEnabled, EncryptionFeaturesRequested, EncryptionFeaturesSupported,
        HighQualitySurroundEnabled, HighQualitySurroundSupported, ListenerCallbacks,
        NegotiatedVideoFormat, RemoteAddr, RtspPortNumber, StreamConfig, VideoCallbacks,
        VideoPortNumber,
    },
    controller_haptics::ML_FF_HAPTICS_PCM,
    limelight::{
        CAPABILITY_INTRA_REFRESH, CAPABILITY_SLOW_OPUS_DECODER,
        CAPABILITY_SUPPORTS_ARBITRARY_AUDIO_DURATION, ENCFLG_AUDIO, ENCFLG_VIDEO,
        PYROWAVE_FEATURE_RECORD_FRAMING, STREAM_CFG_AUTO, STREAM_CFG_LOCAL, STREAM_CFG_REMOTE,
        StreamConfiguration, VIDEO_FORMAT_MASK_10BIT, VIDEO_FORMAT_MASK_AV1,
        VIDEO_FORMAT_MASK_H265, VIDEO_FORMAT_MASK_PYROWAVE, VIDEO_FORMAT_MASK_YUV444,
        get_channel_count_from_audio_configuration, get_channel_mask_from_audio_configuration,
    },
    limelight_internal::{
        HIGH_AUDIO_BITRATE_THRESHOLD, LOW_AUDIO_BITRATE_TRESHOLD, ML_FF_FEC_STATUS,
        ML_FF_SESSION_ID_V1, SS_ENC_AUDIO, SS_ENC_CONTROL_V2, SS_ENC_VIDEO,
        is_app_version_at_least, is_sunshine,
    },
    misc::isReferenceFrameInvalidationSupportedByDecoder,
    platform::limelog,
    platform_sockets::{AF_INET, URLSAFESTRING_LEN, addrToUrlSafeString},
    video::EncVideoHeader,
};

fn add_attribute(sdp: &mut String, name: impl Display, value: impl Display) {
    write!(sdp, "a={name}:{value} \r\n").unwrap();
}

fn add_gen3_options(sdp: &mut String, addr: &str) {
    add_attribute(sdp, "x-nv-general.serverAddress", addr);

    // Binary payloads: htonl(0x42774141), htonl(0x41514141), htonl(0x42414141), htonl(0x42514141)
    add_attribute(sdp, "x-nv-general.featureFlags", "BwAA");
    for i in 0..4 {
        add_attribute(
            sdp,
            format_args!("x-nv-video[{i}].transferProtocol"),
            "AQAA",
        );
    }
    add_attribute(sdp, "x-nv-video[0].rateControlMode", "BAAA");
    for i in 1..4 {
        add_attribute(sdp, format_args!("x-nv-video[{i}].rateControlMode"), "BQAA");
    }

    add_attribute(sdp, "x-nv-vqos[0].bw.flags", "14083");

    for i in 0..4 {
        add_attribute(
            sdp,
            format_args!("x-nv-vqos[{i}].videoQosMaxConsecutiveDrops"),
            "0",
        );
    }
}

fn add_gen5_options(sdp: &mut String, config: &StreamConfiguration, encryption_enabled: u32) {
    debug_assert!(!unsafe { AudioEncryptionEnabled });

    if is_app_version_at_least(7, 1, 431) {
        // RI encryption is always enabled
        let mut feature_flags: u32 = 0x07 | 0x80;

        // Enable audio encryption if the client opted in or the host required it
        if config.encryption_flags & ENCFLG_AUDIO != 0 || encryption_enabled & SS_ENC_AUDIO != 0 {
            feature_flags |= 0x20;
            unsafe { AudioEncryptionEnabled = true };
        }

        add_attribute(sdp, "x-nv-general.featureFlags", feature_flags);

        // Ask for the encrypted control protocol to ensure remote input will be encrypted.
        // This used to be done via separate RI encryption, but now it is all or nothing.
        add_attribute(sdp, "x-nv-general.useReliableUdp", "13");

        // Require at least 2 FEC packets for small frames. If a frame has fewer data shards
        // than would generate 2 FEC shards, it will increase the FEC percentage for that frame
        // above the set value (even going as high as 200% FEC to generate 2 FEC shards from a
        // 1 data shard frame).
        add_attribute(sdp, "x-nv-vqos[0].fec.minRequiredFecPackets", "2");

        // BLL-FEC appears to adjust dynamically based on the loss rate and instantaneous bitrate
        // of each frame, however we can't dynamically control it from our side yet. As a result,
        // the effective FEC amount is significantly lower (single digit percentages for many
        // large frames) and the result is worse performance during packet loss. Disabling BLL-FEC
        // results in GFE 3.26 falling back to the legacy FEC method as we would like.
        add_attribute(sdp, "x-nv-vqos[0].bllFec.enable", "0");
    } else {
        add_attribute(sdp, "x-nv-general.useReliableUdp", "1");
        add_attribute(sdp, "x-nv-ri.useControlChannel", "1");

        let repair_percent = if config.width >= 3840 && config.height >= 2160 {
            "5"
        } else {
            "20"
        };
        add_attribute(sdp, "x-nv-vqos[0].fec.repairPercent", repair_percent);
    }

    if is_app_version_at_least(7, 1, 446) && (config.width < 720 || config.height < 540) {
        // We enable DRC with a static DRC table for very low resoutions on GFE 3.26 to work around
        // a bug that causes nvstreamer.exe to crash due to failing to populate a list of valid resolutions.
        //
        // Despite the fact that the DRC table doesn't include our target streaming resolution, we still
        // seem to stream at the target resolution, presumably because we don't send control data to tell
        // the host otherwise.
        add_attribute(sdp, "x-nv-vqos[0].drc.enable", "1");
        add_attribute(sdp, "x-nv-vqos[0].drc.tableType", "2");
    } else {
        add_attribute(sdp, "x-nv-vqos[0].drc.enable", "0");
    }

    // Recovery mode can cause the FEC percentage to change mid-frame, which
    // breaks many assumptions in RTP FEC queue.
    add_attribute(sdp, "x-nv-general.enableRecoveryMode", "0");
}

fn add_attributes(sdp: &mut String, addr: &str) {
    let app_version_major = unsafe { AppVersionQuad[0] };
    let mut config = unsafe { StreamConfig };
    let negotiated_video_format = unsafe { NegotiatedVideoFormat };
    let video_capabilities = unsafe { VideoCallbacks.capabilities };
    let audio_capabilities = unsafe { AudioCallbacks.capabilities };
    let mut encryption_enabled = unsafe { EncryptionFeaturesEnabled };

    debug_assert!(config.streaming_remotely != STREAM_CFG_AUTO);

    if is_sunshine() {
        let mut moonlight_feature_flags = ML_FF_FEC_STATUS | ML_FF_SESSION_ID_V1;
        if unsafe { ListenerCallbacks.controller_haptics }.is_some() {
            moonlight_feature_flags |= ML_FF_HAPTICS_PCM;
        }
        add_attribute(sdp, "x-ml-general.featureFlags", moonlight_feature_flags);

        let supported = unsafe { EncryptionFeaturesSupported };
        let requested = unsafe { EncryptionFeaturesRequested };

        // New-style control stream encryption is low overhead, so we enable it any time it is supported
        if supported & SS_ENC_CONTROL_V2 != 0 {
            encryption_enabled |= SS_ENC_CONTROL_V2;
        }

        if supported & SS_ENC_VIDEO != 0 && config.encryption_flags & ENCFLG_VIDEO != 0 {
            encryption_enabled |= SS_ENC_VIDEO;
        } else if requested & SS_ENC_VIDEO != 0 && config.encryption_flags & ENCFLG_VIDEO == 0 {
            limelog!(
                c"Enabling video encryption by host request despite client opt-out. Performance may suffer!"
            );
            encryption_enabled |= SS_ENC_VIDEO;
        }

        if supported & SS_ENC_AUDIO != 0 && config.encryption_flags & ENCFLG_AUDIO != 0 {
            encryption_enabled |= SS_ENC_AUDIO;
        } else if requested & SS_ENC_AUDIO != 0 && config.encryption_flags & ENCFLG_AUDIO == 0 {
            limelog!(
                c"Enabling audio encryption by host request despite client opt-out. Audio quality may suffer!"
            );
            encryption_enabled |= SS_ENC_AUDIO;
        }

        unsafe { EncryptionFeaturesEnabled = encryption_enabled };
        add_attribute(sdp, "x-ss-general.encryptionEnabled", encryption_enabled);

        let chroma_sampling_type = negotiated_video_format & VIDEO_FORMAT_MASK_YUV444 != 0;
        add_attribute(
            sdp,
            "x-ss-video[0].chromaSamplingType",
            u8::from(chroma_sampling_type),
        );

        let intra_refresh = video_capabilities & CAPABILITY_INTRA_REFRESH != 0;
        add_attribute(sdp, "x-ss-video[0].intraRefresh", u8::from(intra_refresh));
    }

    add_attribute(sdp, "x-nv-video[0].clientViewportWd", config.width);
    add_attribute(sdp, "x-nv-video[0].clientViewportHt", config.height);
    add_attribute(sdp, "x-nv-video[0].maxFPS", config.fps);

    if encryption_enabled & SS_ENC_VIDEO != 0 {
        debug_assert!(config.packet_size % 16 == 0);
        config.packet_size = config
            .packet_size
            .wrapping_sub(size_of::<EncVideoHeader>() as c_int);
        unsafe { StreamConfig.packet_size = config.packet_size };
    }
    add_attribute(sdp, "x-nv-video[0].packetSize", config.packet_size);

    add_attribute(sdp, "x-nv-video[0].rateControlMode", "4");
    add_attribute(sdp, "x-nv-video[0].timeoutLengthMs", "7000");
    add_attribute(sdp, "x-nv-video[0].framesWithInvalidRefThreshold", "0");

    // 20% of the video bitrate will added to the user-specified bitrate for FEC
    let mut adjusted_bitrate = (f64::from(config.bitrate) * 0.80) as c_int;

    // Use more strict bitrate logic when streaming remotely. The theory here is that remote
    // streaming is much more bandwidth sensitive. Someone might select 5 Mbps because that's
    // really all they have, so we need to be careful not to exceed the cap, even counting
    // things like audio and control data.
    if config.streaming_remotely == STREAM_CFG_REMOTE && adjusted_bitrate > 500 {
        // Subtract 500 Kbps to leave room for audio and control. On remote streams,
        // GFE will use 96Kbps stereo audio. For local streams, it will choose 512Kbps.
        adjusted_bitrate -= 500;
    }

    // GFE currently imposes a limit of 100 Mbps for the video bitrate. It will automatically
    // impose that on maximumBitrateKbps but not on initialBitrateKbps. We will impose the cap
    // ourselves so initialBitrateKbps does not exceed maximumBitrateKbps.
    adjusted_bitrate = adjusted_bitrate.min(100000);

    // We don't support dynamic bitrate scaling properly (it tends to bounce between min and max and never
    // settle on the optimal bitrate if it's somewhere in the middle), so we'll just latch the bitrate
    // to the requested value.
    if app_version_major >= 5 {
        add_attribute(sdp, "x-nv-video[0].initialBitrateKbps", adjusted_bitrate);
        add_attribute(
            sdp,
            "x-nv-video[0].initialPeakBitrateKbps",
            adjusted_bitrate,
        );
        add_attribute(sdp, "x-nv-vqos[0].bw.minimumBitrateKbps", adjusted_bitrate);
        add_attribute(sdp, "x-nv-vqos[0].bw.maximumBitrateKbps", adjusted_bitrate);

        // Send the configured bitrate to Sunshine hosts, so they can adjust for dynamic FEC percentage
        if is_sunshine() {
            add_attribute(
                sdp,
                "x-ml-video.configuredBitrateKbps",
                config.bitrate as u32,
            );
        }
    } else {
        if config.streaming_remotely == STREAM_CFG_REMOTE {
            add_attribute(sdp, "x-nv-video[0].averageBitrate", "4");
            add_attribute(sdp, "x-nv-video[0].peakBitrate", "4");
        }

        add_attribute(sdp, "x-nv-vqos[0].bw.minimumBitrate", adjusted_bitrate);
        add_attribute(sdp, "x-nv-vqos[0].bw.maximumBitrate", adjusted_bitrate);
    }

    // FEC must be enabled for proper packet sequencing to be done by RTP FEC queue
    add_attribute(sdp, "x-nv-vqos[0].fec.enable", "1");

    add_attribute(sdp, "x-nv-vqos[0].videoQualityScoreUpdateTime", "5000");

    // If the remote host is local (RFC 1918), enable QoS tagging for our traffic. Windows qWave
    // will disable it if the host is off-link, *however* Windows may get it wrong in cases where
    // the host is directly connected to the Internet without a NAT. In this case, it may send DSCP
    // marked traffic off-link and it could lead to black holes due to misconfigured ISP hardware
    // or CPE. For this reason, we only enable it in cases where it looks like it will work.
    //
    // Even though IPv6 hardware should be much less likely to have this issue, we can't tell
    // if our address is a NAT64 synthesized IPv6 address or true end-to-end IPv6. If it's the
    // former, it may have the same problem as other IPv4 traffic.
    let (video_qos_type, audio_qos_type) = if config.streaming_remotely == STREAM_CFG_LOCAL {
        ("5", "4")
    } else {
        ("0", "0")
    };
    add_attribute(sdp, "x-nv-vqos[0].qosTrafficType", video_qos_type);
    add_attribute(sdp, "x-nv-aqos.qosTrafficType", audio_qos_type);

    match app_version_major {
        3 => add_gen3_options(sdp, addr),
        4 => add_attribute(
            sdp,
            "x-nv-general.serverAddress",
            format_args!("rtsp://{addr}:{}", unsafe { RtspPortNumber }),
        ),
        _ => add_gen5_options(sdp, &config, encryption_enabled),
    }

    let audio_channel_count =
        get_channel_count_from_audio_configuration(config.audio_configuration);
    let audio_channel_mask = get_channel_mask_from_audio_configuration(config.audio_configuration);

    if app_version_major >= 4 {
        // Use slicing for increased performance on some decoders
        let slices_per_frame = (video_capabilities >> 24) as u8;
        add_attribute(
            sdp,
            "x-nv-video[0].videoEncoderSlicesPerFrame",
            slices_per_frame.max(1),
        );

        if negotiated_video_format & VIDEO_FORMAT_MASK_PYROWAVE != 0 {
            add_attribute(sdp, "x-nv-vqos[0].bitStreamFormat", "3");

            // Aurora-compatible attributes: their presence tells PyroWave hosts that
            // we parse record framing. We never ask for their adaptive modes.
            add_attribute(sdp, "x-ss-video[0].pyrowaveAdaptiveFec", "0");
            add_attribute(sdp, "x-ss-video[0].pyrowaveAdaptiveBitrate", "0");
            add_attribute(
                sdp,
                "x-ss-video[0].pyrowaveFeatures",
                PYROWAVE_FEATURE_RECORD_FRAMING,
            );

            if config.pyrowave_link_mbps > 0 {
                add_attribute(
                    sdp,
                    "x-ss-video[0].pyrowaveLinkMbps",
                    config.pyrowave_link_mbps,
                );
            }
            if config.pyrowave_pace_mbps > 0 {
                add_attribute(
                    sdp,
                    "x-ss-video[0].pyrowavePaceMbps",
                    config.pyrowave_pace_mbps,
                );
            }
        } else if negotiated_video_format & VIDEO_FORMAT_MASK_AV1 != 0 {
            add_attribute(sdp, "x-nv-vqos[0].bitStreamFormat", "2");
        } else if negotiated_video_format & VIDEO_FORMAT_MASK_H265 != 0 {
            add_attribute(sdp, "x-nv-clientSupportHevc", "1");
            add_attribute(sdp, "x-nv-vqos[0].bitStreamFormat", "1");

            if !is_app_version_at_least(7, 1, 408) {
                // This disables split frame encode on GFE 3.10 which seems to produce broken
                // HEVC output at 1080p60 (full of artifacts even on the SHIELD itself, go figure).
                // It now appears to work fine on GFE 3.14.1.
                limelog!(c"Disabling split encode for HEVC on older GFE version");
                add_attribute(sdp, "x-nv-video[0].encoderFeatureSetting", "0");
            }
        } else {
            add_attribute(sdp, "x-nv-clientSupportHevc", "0");
            add_attribute(sdp, "x-nv-vqos[0].bitStreamFormat", "0");
        }

        if app_version_major >= 7 {
            let hdr = negotiated_video_format & VIDEO_FORMAT_MASK_10BIT != 0;
            add_attribute(sdp, "x-nv-video[0].dynamicRangeMode", u8::from(hdr));

            // If the decoder supports reference frame invalidation, that indicates it also supports
            // the maximum number of reference frames allowed by the codec. Even if we can't use RFI
            // due to lack of host support, we can still allow the host to pick a number of reference
            // frames greater than 1 to improve encoding efficiency.
            // Otherwise restrict the video stream to 1 reference frame. This helps to improve
            // compatibility with some decoders that don't like the default of having 16 reference frames.
            let rfi = isReferenceFrameInvalidationSupportedByDecoder();
            add_attribute(sdp, "x-nv-video[0].maxNumReferenceFrames", u8::from(!rfi));

            add_attribute(
                sdp,
                "x-nv-video[0].clientRefreshRateX100",
                config.client_refresh_rate_x100,
            );
        }

        add_attribute(sdp, "x-nv-audio.surround.numChannels", audio_channel_count);
        add_attribute(sdp, "x-nv-audio.surround.channelMask", audio_channel_mask);
        add_attribute(
            sdp,
            "x-nv-audio.surround.enable",
            u8::from(audio_channel_count > 2),
        );
    }

    if app_version_major >= 7 {
        let high_quality = config.bitrate >= HIGH_AUDIO_BITRATE_THRESHOLD
            && audio_channel_count > 2
            && unsafe { HighQualitySurroundSupported }
            && audio_capabilities & CAPABILITY_SLOW_OPUS_DECODER == 0;
        add_attribute(
            sdp,
            "x-nv-audio.surround.AudioQuality",
            u8::from(high_quality),
        );

        // Let the audio stream code know that it needs to disable coupled streams when
        // decoding this audio stream.
        unsafe { HighQualitySurroundEnabled = high_quality };

        // Use 10 ms packets for slow devices and networks to balance latency and bandwidth usage,
        // 5 ms packets otherwise for lowest latency
        let packet_duration = if !high_quality
            && (audio_capabilities & CAPABILITY_SLOW_OPUS_DECODER != 0
                || (audio_capabilities & CAPABILITY_SUPPORTS_ARBITRARY_AUDIO_DURATION != 0
                    && config.bitrate < LOW_AUDIO_BITRATE_TRESHOLD))
        {
            10
        } else {
            5
        };
        unsafe { AudioPacketDuration = packet_duration };
        add_attribute(sdp, "x-nv-aqos.packetDuration", packet_duration);

        add_attribute(
            sdp,
            "x-nv-video[0].encoderCscMode",
            config.color_space << 1 | config.color_range,
        );
    } else {
        // High quality audio mode and durations other than 5 ms are not supported on legacy servers
        unsafe {
            AudioPacketDuration = 5;
            HighQualitySurroundEnabled = false;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getSdpPayloadForStreamConfig(
    rtsp_client_version: c_int,
    length: *mut c_int,
) -> *mut c_char {
    let mut url_safe_addr = [0 as c_char; URLSAFESTRING_LEN];
    unsafe {
        addrToUrlSafeString(
            &raw mut RemoteAddr,
            url_safe_addr.as_mut_ptr(),
            url_safe_addr.len(),
        )
    };
    let url_safe_addr = unsafe { CStr::from_ptr(url_safe_addr.as_ptr()) }.to_string_lossy();

    let address_family = if unsafe { RemoteAddr.ss_family } as c_int == AF_INET as c_int {
        "IPv4"
    } else {
        "IPv6"
    };
    let mut sdp = format!(
        "v=0\r\no=android 0 {rtsp_client_version} IN {address_family} {url_safe_addr}\r\ns=NVIDIA Streaming Client\r\n"
    );

    let header_len = sdp.len();

    add_attributes(&mut sdp, &url_safe_addr);

    if header_len >= 128 {
        debug_assert!(false);
        return ptr::null_mut();
    }

    let video_port = if unsafe { AppVersionQuad[0] } < 4 {
        47996
    } else {
        unsafe { VideoPortNumber }
    };
    write!(sdp, "t=0 0\r\nm=video {video_port}  \r\n").unwrap();

    let payload = unsafe { libc::malloc(sdp.len() + 1) }.cast::<u8>();
    if payload.is_null() {
        return ptr::null_mut();
    }
    unsafe {
        ptr::copy_nonoverlapping(sdp.as_ptr(), payload, sdp.len());
        *payload.add(sdp.len()) = 0;
        *length = sdp.len() as c_int;
    }
    payload.cast()
}
