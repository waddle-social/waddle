package social.waddle.android.feature.login

import kotlinx.coroutines.flow.StateFlow
import social.waddle.android.client.server.ServerSelection

/** The slice of server selection the login flow uses, as a test seam. */
interface LoginServerGateway {
    /** The origin in use. */
    val current: StateFlow<String>

    /** The build's default XMPP domain, resolved through discovery. */
    val defaultDomain: String

    /** A server other than the default domain's was chosen. */
    val isCustom: Boolean

    /** Validate a typed domain, address or URL and resolve it to the origin serving the auth API. */
    suspend fun resolve(input: String): Result<String>

    /** Persist and switch to a resolved origin. */
    suspend fun select(origin: String)

    /** Switch to the origin [defaultDomain] resolved to. */
    suspend fun selectDefault(origin: String)
}

class SelectionLoginServerGateway(
    private val selection: ServerSelection,
    private val discover: suspend (String) -> Result<String>,
) : LoginServerGateway {
    override val current: StateFlow<String> = selection.current
    override val defaultDomain: String = selection.defaultDomain
    override val isCustom: Boolean get() = selection.isCustom

    override suspend fun resolve(input: String): Result<String> = discover(input)

    override suspend fun select(origin: String) = selection.select(origin)

    override suspend fun selectDefault(origin: String) = selection.selectDefault(origin)
}
