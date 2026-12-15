package dev.afflux.app

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.preferencesDataStore
import kotlinx.coroutines.flow.first
import java.security.KeyStore
import java.security.MessageDigest
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

private val Context.vaultDataStore by preferencesDataStore(name = "afflux_keystore_vault")

private val KEY_MASTER_ID = stringPreferencesKey("master_key_id")
private val KEY_WRAPPED_BLOB = stringPreferencesKey("wrapped_master_key")

private const val ANDROID_KEYSTORE = "AndroidKeyStore"
private const val WRAP_ALIAS = "afflux_master_wrap_v1"
private const val GCM_TAG_BITS = 128

object AndroidKeyVault {
    private fun getOrCreateWrappingKey(): SecretKey {
        val ks = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
        val existing = ks.getKey(WRAP_ALIAS, null) as? SecretKey
        if (existing != null) return existing

        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
        gen.init(
            KeyGenParameterSpec.Builder(
                WRAP_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return gen.generateKey()
    }

    private fun keyIdHex(rawKey: ByteArray): String {
        val digest = MessageDigest.getInstance("SHA-256").digest(rawKey)
        return digest.take(8).joinToString("") { "%02x".format(it) }
    }

    /**
     * Loads or initializes a 256-bit master key wrapped with Android Keystore AES-256-GCM
     * and persisted in Jetpack DataStore. Fails closed if `master_key_id` exists in DataStore
     * but the wrapped blob is missing, corrupted, or fails authentication.
     */
    suspend fun loadOrInitMasterKey(context: Context): Pair<ByteArray, String> {
        val prefs = context.vaultDataStore.data.first()
        val recordedId = prefs[KEY_MASTER_ID]
        val wrappedEncoded = prefs[KEY_WRAPPED_BLOB]

        if (recordedId != null) {
            check(wrappedEncoded != null) {
                "Fail-closed: master_key_id=$recordedId exists in DataStore without wrapped blob"
            }
            val raw = Base64.decode(wrappedEncoded, Base64.NO_WRAP)
            check(raw.size > 12) { "Fail-closed: malformed wrapped master key" }
            val iv = raw.copyOfRange(0, 12)
            val ciphertext = raw.copyOfRange(12, raw.size)

            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, getOrCreateWrappingKey(), GCMParameterSpec(GCM_TAG_BITS, iv))
            val masterKey = cipher.doFinal(ciphertext)
            val actualId = keyIdHex(masterKey)
            check(actualId == recordedId) {
                "Fail-closed: key_id mismatch ($actualId != $recordedId)"
            }
            return masterKey to actualId
        }

        val masterKey = ByteArray(32).also { SecureRandom().nextBytes(it) }
        val keyId = keyIdHex(masterKey)

        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, getOrCreateWrappingKey())
        val iv = cipher.iv
        val ciphertext = cipher.doFinal(masterKey)
        val combined = iv + ciphertext
        val encoded = Base64.encodeToString(combined, Base64.NO_WRAP)

        context.vaultDataStore.edit { mutable ->
            mutable[KEY_MASTER_ID] = keyId
            mutable[KEY_WRAPPED_BLOB] = encoded
        }
        return masterKey to keyId
    }
}
