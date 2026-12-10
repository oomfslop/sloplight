# Android.mk for moonlight-core and binding
MY_LOCAL_PATH := $(call my-dir)

include $(call all-subdir-makefiles)

LOCAL_PATH := $(MY_LOCAL_PATH)

# The protocol library the whole repo shares, built by cargo (the cargoBuild* tasks in build.gradle)
include $(CLEAR_VARS)
LOCAL_MODULE := moonlight-common
RUST_TARGET_arm64-v8a := aarch64-linux-android
RUST_TARGET_armeabi-v7a := armv7-linux-androideabi
RUST_TARGET_x86 := i686-linux-android
RUST_TARGET_x86_64 := x86_64-linux-android
LOCAL_SRC_FILES := ../../../../build/rust/$(RUST_TARGET_$(TARGET_ARCH_ABI))/$(if $(filter 1,$(NDK_DEBUG)),debug,release)/libmoonlight_common.a
LOCAL_EXPORT_C_INCLUDES := $(LOCAL_PATH)/../../../../../../moonlight-common-c/src
include $(PREBUILT_STATIC_LIBRARY)

include $(CLEAR_VARS)
LOCAL_MODULE    := moonlight-core

LOCAL_SRC_FILES := simplejni.c \
                   callbacks.c \
                   minisdl.c

LOCAL_LDLIBS := -llog

LOCAL_STATIC_LIBRARIES := moonlight-common libopus cpufeatures
LOCAL_LDFLAGS += -Wl,--exclude-libs,ALL

LOCAL_BRANCH_PROTECTION := standard

include $(BUILD_SHARED_LIBRARY)

$(call import-module,android/cpufeatures)