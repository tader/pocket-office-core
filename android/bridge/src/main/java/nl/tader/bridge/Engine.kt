package nl.tader.bridge
import android.content.Context
import android.os.*
import org.json.*
import java.util.concurrent.Executors
object Native { init { System.loadLibrary("pocket_bridge") }; external fun request(json:ByteArray):ByteArray }
class Engine(context:Context,database:String="pocket.sqlite") {
 private val db=java.io.File(context.filesDir,database).absolutePath
 companion object { var changed:(()->Unit)?=null; private val ids=java.util.concurrent.atomic.AtomicLong(System.currentTimeMillis()); fun nextId()=ids.incrementAndGet(); private val worker=Executors.newSingleThreadExecutor() }
 fun call(r:JSONObject,done:(Any?)->Unit={},fail:(String)->Unit={}) {worker.execute{try{r.put("db",db);val out=JSONObject(String(Native.request(r.toString().toByteArray(Charsets.UTF_8)),Charsets.UTF_8));Handler(Looper.getMainLooper()).post{if(out.optBoolean("ok")){done(out.opt("value"));val op=r.optString("op");if(op in listOf("office_conflict_resolve","office_agenda_set","office_calendar_color","office_calendar_mark","office_calendar_create_local","save","office_flush","document_rename","delete","agenda_put","agenda_delete","office_calendar_submit","system_save","system_move","system_delete","system_restore_app"))changed?.invoke()}else fail(out.optString("error"))}}catch(e:LinkageError){Handler(Looper.getMainLooper()).post{fail("Native library niet beschikbaar: "+e.message)}}catch(e:Exception){Handler(Looper.getMainLooper()).post{fail(e.message?:"Opslagfout")}}} }
 fun list(done:(JSONArray)->Unit,fail:(String)->Unit){call(JSONObject().put("op","list"),{done(it as JSONArray)},fail)}
}
