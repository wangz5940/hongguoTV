package com.hongguotv.nativeapp

import com.hongguotv.core.ContentRepository
import com.hongguotv.core.PlaybackDeviceRegistrationException
import com.hongguotv.core.PlaybackDeviceSession
import java.util.concurrent.TimeUnit
import okhttp3.OkHttpClient
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [26], qualifiers = "w960dp-h540dp-land-mdpi")
class PlaybackDeviceIntegrationTest {
    private fun field(target: Any, name: String): Any? =
        target.javaClass.getDeclaredField(name).apply { isAccessible = true }.get(target)

    @Test
    fun homepageAndFullscreenShareThePersistentDeviceAndAccountProvider() {
        val controller = Robolectric.buildActivity(MainActivity::class.java).create()
        val activity = controller.get()
        val session = field(activity, "playbackSession") as PlaybackDeviceSession
        val contexts = field(activity, "playbackContexts") as com.hongguotv.core.PlaybackContextProvider
        val home = PublicFeedBackend(720, playbackSession = session, playbackContexts = contexts)
        try {
            val fullscreenRepository = field(controller.get(), "repository")!!
            val homeRepository = field(home, "repository")!!
            assertSame(session, field(fullscreenRepository, "playbackSession"))
            assertSame(contexts, field(fullscreenRepository, "playbackContexts"))
            assertSame(contexts, field(homeRepository, "playbackContexts"))
            assertFalse(contexts.accountPlaybackEnabled)
            @Suppress("UNCHECKED_CAST")
            val fullscreenUsesContext = field(fullscreenRepository, "usePlaybackContext") as (() -> Boolean)
            @Suppress("UNCHECKED_CAST")
            val homeUsesContext = field(homeRepository, "usePlaybackContext") as (() -> Boolean)
            assertFalse(fullscreenUsesContext())
            assertFalse(homeUsesContext())
            contexts.configure(true, null)
            assertTrue(fullscreenUsesContext())
            assertTrue(homeUsesContext())
            assertSame(
                field(fullscreenRepository, "playbackSession"),
                field(homeRepository, "playbackSession"),
            )
        } finally {
            home.close()
            controller.destroy()
        }
    }

    @Test
    fun registrationFailureHasItsOwnSafeCategory() {
        val error =
            PlaybackDeviceRegistrationException(java.io.IOException("test-only private response"))
        assertEquals("播放设备注册失败", playbackFailureSummary(error))
        assertFalse(playbackFailureSummary(error).contains("private response"))
        assertEquals("stage=register", diagnosticDetail(error))
        assertEquals("stage=register result=invalid-response", diagnosticDetail(PlaybackDeviceRegistrationException()))
    }

    @Test
    fun registrationDnsFailureHasAUsableHintAndNoHostFromTheException() {
        val error = PlaybackDeviceRegistrationException(java.net.UnknownHostException("fixture-private-host"))
        assertEquals("无法解析播放注册域名，请检查电视 DNS 或广告过滤", playbackFailureSummary(error))
        assertEquals("stage=register · network=dns", diagnosticDetail(error))
    }

    @Test
    fun playbackRegistrationPreservesTheContentTypeOnTheWireAndReportsHttpFailure() {
        MockWebServer().use { server ->
            server.enqueue(MockResponse().setResponseCode(503).setBody("test-only private response"))
            val http = OkHttpClient.Builder().addInterceptor { chain ->
                val request = chain.request()
                chain.proceed(request.newBuilder().url(server.url(request.url.encodedPath)).build())
            }.build()
            val repository = ContentRepository(http, playbackSession = PlaybackDeviceSession())

            val error = assertThrows(PlaybackDeviceRegistrationException::class.java) {
                repository.streamLadderWithCompatibility("123")
            }
            val request = checkNotNull(server.takeRequest(1, TimeUnit.SECONDS))
            assertEquals("/service/2/device_register/", request.path)
            assertEquals("POST", request.method)
            assertEquals("application/octet-stream;tt-data=a", request.getHeader("Content-Type"))
            assertEquals("stage=register · http=503", diagnosticDetail(error))
            assertEquals(1, server.requestCount)
        }
    }
}
