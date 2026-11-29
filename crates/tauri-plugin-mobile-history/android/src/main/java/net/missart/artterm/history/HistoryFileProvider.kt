package net.missart.artterm.history

import androidx.core.content.FileProvider

// Distinct provider class so manifest merger does not fuse this entry
// with the app's own androidx.core.content.FileProvider (same class name
// would collide on authorities and FILE_PROVIDER_PATHS meta-data).
class HistoryFileProvider : FileProvider()
