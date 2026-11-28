package org.rasun.android

import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.withContext
import org.rasun.core.RasunService
import org.rasun.core.ServiceSnapshot

/** Latest-state updates are coalesced; this is not an audit/event stream. */
fun RasunService.statusFlow(): Flow<ServiceSnapshot> = flow {
    var latest = status()
    emit(latest)
    while (true) {
        latest = nextStatus(latest) ?: return@flow
        emit(latest)
    }
}

/** Call once from the service owner's finally block, after stopping collectors. */
suspend fun RasunService.stopAndClose() = withContext(NonCancellable) {
    requestStop()
    try {
        waitStopped()
    } finally {
        destroy()
    }
}
