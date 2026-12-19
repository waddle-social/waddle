package social.waddle.android.feature.meeting

import android.app.Application
import android.content.Intent
import android.content.res.XmlResourceParser
import androidx.core.net.toUri
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.annotation.Config
import org.xmlpull.v1.XmlPullParser
import social.waddle.android.MainActivity

/** Which links the system may hand the app, as the built manifest says it. */
@RunWith(AndroidJUnit4::class)
@Config(sdk = [35], application = Application::class)
class MeetingLinkFilterTest {
    private val context = ApplicationProvider.getApplicationContext<Application>()

    /** The activity that a tap on [address] in a browser or a mail would reach. */
    private fun handlerOf(address: String): String? {
        val tap = Intent(Intent.ACTION_VIEW, address.toUri())
            .addCategory(Intent.CATEGORY_BROWSABLE)
            .addCategory(Intent.CATEGORY_DEFAULT)
            .setPackage(context.packageName)
        return context.packageManager.resolveActivity(tap, 0)?.activityInfo?.name
    }

    @Test
    fun `a meeting link reaches the main activity`() {
        assertEquals(MainActivity::class.java.name, handlerOf("https://waddle.chat/meet/3f2a"))
        assertEquals(
            "from the address bar, with the sender's account",
            MainActivity::class.java.name,
            handlerOf("https://waddle.chat/a/0123456789abcdef/meet/3f2a"),
        )
    }

    @Test
    fun `nothing else on the web does`() {
        assertNull(handlerOf("https://waddle.chat/"))
        assertNull(handlerOf("https://waddle.chat/meet"))
        assertNull(handlerOf("https://waddle.chat/meeting/3f2a"))
        assertNull(handlerOf("https://waddle.chat/a/0123456789abcdef"))
        assertNull(handlerOf("https://waddle.chat/a/0123456789abcdef/"))
        assertNull(handlerOf("https://waddle.chat/a/0123456789abcdef/calendar"))
        assertNull(handlerOf("https://waddle.chat/a/0123456789abcdef/meet/"))
        assertNull(handlerOf("https://waddle.chat/a/0123456789abcdef/rooms/meet/3f2a"))
        assertNull(handlerOf("https://waddle.chat/a/mara/meet/3f2a"))
        assertNull(handlerOf("http://waddle.chat/a/0123456789abcdef/meet/3f2a"))
        assertNull(handlerOf("https://evil.example/a/0123456789abcdef/meet/3f2a"))
        assertNull(handlerOf("http://waddle.chat/meet/3f2a"))
        assertNull(handlerOf("https://www.waddle.chat/meet/3f2a"))
        assertNull(handlerOf("https://evil.example/meet/3f2a"))
    }

    @Test
    fun `the system is asked to verify exactly the link filter`() {
        val verified = mutableListOf<Boolean>()
        context.assets.openXmlResourceParser("AndroidManifest.xml").use { manifest ->
            while (manifest.next() != XmlPullParser.END_DOCUMENT) {
                if (manifest.eventType == XmlPullParser.START_TAG && manifest.name == "intent-filter") {
                    manifest.autoVerify()?.let(verified::add)
                }
            }
        }
        assertEquals(listOf(true), verified)
    }

    /** `null` when the filter does not mention it. */
    private fun XmlResourceParser.autoVerify(): Boolean? = getAttributeValue(ANDROID, "autoVerify")
        ?.let { getAttributeBooleanValue(ANDROID, "autoVerify", false) }

    private companion object {
        const val ANDROID = "http://schemas.android.com/apk/res/android"
    }
}
