#include <jni.h>
#include <stdlib.h>
#include <string.h>
extern char *pocket_request(const char *); extern void pocket_free(char *);
JNIEXPORT jbyteArray JNICALL Java_nl_tader_bridge_Native_request(JNIEnv *env,jobject self,jbyteArray input){
 jsize n=(*env)->GetArrayLength(env,input);char *s=malloc((size_t)n+1);if(!s)return 0;
 (*env)->GetByteArrayRegion(env,input,0,n,(jbyte*)s);s[n]=0;
 if((*env)->ExceptionCheck(env)){free(s);return 0;}
 char *result=pocket_request(s);free(s);size_t len=strlen(result);
 jbyteArray out=(*env)->NewByteArray(env,(jsize)len);
 if(out)(*env)->SetByteArrayRegion(env,out,0,(jsize)len,(jbyte*)result);
 pocket_free(result);return out;
}
