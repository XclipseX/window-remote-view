package com.remoteview.client.audio

import android.media.AudioDeviceInfo
import android.media.MediaRecorder
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class MicPolicyAndRouteTest {

    // --- AudioSource selection policy ---

    @Test
    fun softwareAec3PrefersUnprocessedAndKeepsModeNormal() {
        val choice = MicAudioPolicy.selectSource(
            aecMode = MicCapture.AEC_MODE_SOFTWARE_AEC3,
            supportsUnprocessed = true,
        )
        assertEquals(MediaRecorder.AudioSource.UNPROCESSED, choice.audioSource)
        assertFalse(choice.useVoiceCommMode)
    }

    @Test
    fun softwareAec3FallsBackToVoiceRecognitionWithoutModeInComm() {
        val choice = MicAudioPolicy.selectSource(
            aecMode = MicCapture.AEC_MODE_SOFTWARE_AEC3,
            supportsUnprocessed = false,
        )
        assertEquals(MediaRecorder.AudioSource.VOICE_RECOGNITION, choice.audioSource)
        assertFalse(choice.useVoiceCommMode)
    }

    @Test
    fun aecOffPreservesSamsungStereoSpeakers() {
        val unprocessed = MicAudioPolicy.selectSource(
            aecMode = MicCapture.AEC_MODE_OFF,
            supportsUnprocessed = true,
        )
        assertEquals(MediaRecorder.AudioSource.UNPROCESSED, unprocessed.audioSource)
        assertFalse(unprocessed.useVoiceCommMode)

        val fallback = MicAudioPolicy.selectSource(
            aecMode = MicCapture.AEC_MODE_OFF,
            supportsUnprocessed = false,
        )
        assertEquals(MediaRecorder.AudioSource.VOICE_RECOGNITION, fallback.audioSource)
        assertFalse(fallback.useVoiceCommMode)
    }

    @Test
    fun hardwareVoiceCommEnablesVoiceCommunicationAndMode() {
        val choiceWithUnproc = MicAudioPolicy.selectSource(
            aecMode = MicCapture.AEC_MODE_HARDWARE_VOICE_COMM,
            supportsUnprocessed = true,
        )
        assertEquals(MediaRecorder.AudioSource.VOICE_COMMUNICATION, choiceWithUnproc.audioSource)
        assertTrue(choiceWithUnproc.useVoiceCommMode)

        val choiceWithoutUnproc = MicAudioPolicy.selectSource(
            aecMode = MicCapture.AEC_MODE_HARDWARE_VOICE_COMM,
            supportsUnprocessed = false,
        )
        assertEquals(MediaRecorder.AudioSource.VOICE_COMMUNICATION, choiceWithoutUnproc.audioSource)
        assertTrue(choiceWithoutUnproc.useVoiceCommMode)
    }

    // --- Headset route classification ---

    @Test
    fun headsetDeviceTypesAreClassifiedCorrectly() {
        val headsetTypes = listOf(
            AudioDeviceInfo.TYPE_WIRED_HEADSET,
            AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
            AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
            AudioDeviceInfo.TYPE_USB_HEADSET,
            AudioDeviceInfo.TYPE_USB_DEVICE,
            AudioDeviceInfo.TYPE_HEARING_AID,
            26, // TYPE_BLE_HEADSET
        )
        for (t in headsetTypes) {
            assertTrue("Expected device type $t to be classified as headset", AudioRouteClassifier.isHeadsetDeviceType(t))
        }

        val speakerTypes = listOf(
            AudioDeviceInfo.TYPE_BUILTIN_SPEAKER,
            AudioDeviceInfo.TYPE_BUILTIN_EARPIECE,
            AudioDeviceInfo.TYPE_BUILTIN_MIC,
            AudioDeviceInfo.TYPE_HDMI,
            AudioDeviceInfo.TYPE_LINE_ANALOG,
        )
        for (t in speakerTypes) {
            assertFalse("Expected device type $t NOT to be classified as headset", AudioRouteClassifier.isHeadsetDeviceType(t))
        }
    }

    @Test
    fun hasHeadsetAndInputKindMapping() {
        assertFalse(AudioRouteClassifier.hasHeadset(emptyList()))
        assertFalse(AudioRouteClassifier.hasHeadset(listOf(AudioDeviceInfo.TYPE_BUILTIN_SPEAKER)))
        assertTrue(
            AudioRouteClassifier.hasHeadset(
                listOf(AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, AudioDeviceInfo.TYPE_USB_HEADSET),
            ),
        )
        assertEquals(MicCapture.INPUT_HEADSET, AudioRouteClassifier.inputKindForRoute(true))
        assertEquals(MicCapture.INPUT_SPEAKER_PHONE, AudioRouteClassifier.inputKindForRoute(false))
    }

    // --- Mic state machine transitions ---

    @Test
    fun micStateTransitionsStartMutePauseResumeStop() {
        val sm = MicStateMachine()
        assertEquals(MicCapture.STATE_OFF, sm.currentState())

        val started = sm.onStart(initialMuted = false)
        assertTrue(started.changed)
        assertEquals(MicCapture.STATE_ACTIVE, started.state)

        // Mute -> Active
        val muted = sm.onSetMuted(true)
        assertTrue(muted.changed)
        assertEquals(MicCapture.STATE_MUTED, muted.state)

        val unmuted = sm.onSetMuted(false)
        assertTrue(unmuted.changed)
        assertEquals(MicCapture.STATE_ACTIVE, unmuted.state)

        // OS preemption -> PausedByOs
        val paused = sm.onOsPaused("Cuộc gọi đến")
        assertTrue(paused.changed)
        assertEquals(MicCapture.STATE_PAUSED_BY_OS, paused.state)
        assertEquals("Cuộc gọi đến", paused.message)

        // User mutes while paused by OS: state remains PausedByOs until OS returns mic
        val muteWhilePaused = sm.onSetMuted(true)
        assertFalse(muteWhilePaused.changed)
        assertEquals(MicCapture.STATE_PAUSED_BY_OS, muteWhilePaused.state)

        // OS returns mic: restores directly into Muted state
        val resumedMuted = sm.onOsResumed()
        assertTrue(resumedMuted.changed)
        assertEquals(MicCapture.STATE_MUTED, resumedMuted.state)
        assertEquals("", resumedMuted.message)

        // Stop -> Off
        val stopped = sm.onStop("Người dùng tắt")
        assertTrue(stopped.changed)
        assertEquals(MicCapture.STATE_OFF, stopped.state)
        assertEquals("Người dùng tắt", stopped.message)
    }

    @Test
    fun micStateErrorBlocksResumeUntilRestart() {
        val sm = MicStateMachine()
        sm.onStart(initialMuted = false)

        val err = sm.onError("Chưa cấp quyền micro")
        assertTrue(err.changed)
        assertEquals(MicCapture.STATE_ERROR, err.state)

        // Calling onOsResumed after fatal error does not reactivate mic
        val ignored = sm.onOsResumed()
        assertFalse(ignored.changed)
        assertEquals(MicCapture.STATE_ERROR, ignored.state)

        // Restarting succeeds cleanly
        val restarted = sm.onStart(initialMuted = false)
        assertTrue(restarted.changed)
        assertEquals(MicCapture.STATE_ACTIVE, restarted.state)
    }
}
