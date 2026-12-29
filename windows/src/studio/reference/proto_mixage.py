# usage: mix.py <dossier voix> <sortie.wav>
import json,sys,numpy as np,soundfile as sf,subprocess,io
from scipy.signal import butter,sosfilt
SR=44100;rng=np.random.default_rng(4)
def load(f,af="anull"):
    b=subprocess.run(["ffmpeg","-v","error","-i",f,"-af",af,"-ac","1","-ar",str(SR),"-f","f32le","-"],capture_output=True,check=True).stdout
    return np.frombuffer(b,np.float32).astype(float)
def filt(x,kind,f):return sosfilt(butter(2,f,kind,fs=SR,output="sos"),x)
norm=lambda x,r:x*r/(np.sqrt(np.mean(x**2))+1e-9)
T=lambda s:np.arange(int(s*SR))/SR
def bed(k,s):
    t=T(s);n=rng.standard_normal(len(t))
    if k=="wind":
        x=load("sfx_raw/Howling_wind.ogg");x=np.tile(x,int(s*SR/len(x))+1)[:len(t)]
    elif k=="rain":
        x=filt(n,"bandpass",[900,9000]);d=np.zeros(len(t));p=rng.integers(0,len(t),int(s*45));d[p]=rng.exponential(1,len(p))
        x=norm(x,.6)+norm(filt(d,"bandpass",[1200,7000]),.5)
    elif k=="sea_waves":
        e=.25+.75*np.maximum(0,np.sin(2*np.pi*t/8.5+.8*np.sin(2*np.pi*t/29)))**1.6
        x=filt(n,"lowpass",700)*e*2+filt(rng.standard_normal(len(t)),"bandpass",[700,4000])*e**3*.7
    elif k=="clock_tick":
        x=np.zeros(len(t));c=T(.03);
        for i,q in enumerate(np.arange(0,s-.1,1.)):
            a=int(q*SR);x[a:a+len(c)]+=np.sin(2*np.pi*(2300 if i%2 else 1900)*c)*np.exp(-c*190)
        return x*.7
    else:
        fs=[110,130.8,164.8,220] if k=="music_calm" else [55,58.3,82.4,110]
        x=sum(np.sin(2*np.pi*f*t+.5*np.sin(2*np.pi*(.07+.03*i)*t))*(.55+.45*np.sin(2*np.pi*t/(11+3*i)+i)) /(1+.4*i) for i,f in enumerate(fs))
    return norm(x,.35)
def shot(k):
    if k=="door_creak":return load("sfx_raw/Door_handle_creaking.ogg","silenceremove=start_periods=1:start_threshold=-45dB")[:int(3.5*SR)]
    if k=="foghorn":
        x=load("sfx_raw/Fog_signal_Bremerhaven.ogg","atrim=0:20,lowpass=f=1200")
        w=SR//2;r=[np.sqrt(np.mean(x[i:i+w]**2)) for i in range(0,len(x)-w,w)]
        a=int(np.argmax(np.array(r)>.5*max(r)))*w;return x[a:a+int(4*SR)]
    if k=="thunder":
        t=T(5);e=np.minimum(t/.06,1)*np.exp(-t/1.4)*(1+.6*np.sin(2*np.pi*2.1*t)*np.sin(2*np.pi*.9*t))
        return norm(filt(rng.standard_normal(len(t)),"lowpass",170)*e,.3)
    x=np.zeros(int(3*SR))
    for i in range(5):
        c=T(.16);h=filt(rng.standard_normal(len(c)),"lowpass",420)*np.exp(-c*32);a=int((.1+.55*i)*SR);x[a:a+len(c)]+=h/abs(h).max()*(.8+.2*rng.random())
    return x
vd,out=sys.argv[1:];cues=json.load(open("script.json",encoding="utf8"))["cues"]
pos=0.;voices=[];shots=[];beds=[];op={};n=0
for c in cues:
    k=c["type"]
    if k=="line":
        x=load(f"{vd}/{n:02}.wav","highpass=f=70");n+=1;a=np.abs(x)>.01
        i,j=np.argmax(a),len(a)-np.argmax(a[::-1]);x=x[max(0,i-2000):j+4000]
        x=x*.1/np.sqrt(np.mean(x[np.abs(x)>.01]**2));voices.append((pos,x,c.get("pan",0)));pos+=len(x)/SR+.35
    elif k=="silence":pos+=c["seconds"]
    elif k=="sfx":x=shot(c["sound"]);shots.append((pos,x/np.abs(x).max()*c["volume"]*.07,c.get("pan",0)))
    elif k.endswith("start"):op[c["sound"]]=(pos,c)
    else:
        a,s=op.pop(c["sound"]);beds.append((a,pos+c["fade_s"],s,c["fade_s"]))
for a,s in op.values():beds.append((a,pos+3,s,3))
N=int((max(b[1] for b in beds)+1)*SR);V=np.zeros((N,2));M=V.copy();X=V.copy()
def put(D,p,x,pan):
    a=int(p*SR);x=x[:N-a];g=(pan+1)*np.pi/4;D[a:a+len(x),0]+=x*np.cos(g)*1.414;D[a:a+len(x),1]+=x*np.sin(g)*1.414
for p,x,q in voices:put(V,p,x,q)
for p,x,q in shots:put(X,p,x,q)
for a,b,s,fo in beds:
    x=bed(s["sound"],b-a)*s["volume"]*.18;f=int(s["fade_s"]*SR);x[:f]*=np.linspace(0,1,f);o=int(fo*SR);x[-o:]*=np.linspace(1,0,o);put(M,a,x,0)
env=np.zeros(N)
for p,x,_ in voices:env[int(p*SR):int(p*SR)+len(x)]=1
k=int(.4*SR);cs=np.cumsum(np.r_[np.zeros(k),env]);env=(cs[k:]-cs[:-k])/k
Y=V+X+M*(1-.45*env)[:,None]
sf.write(out,Y/max(1,np.abs(Y).max()/.95),SR)
subprocess.run(["ffmpeg","-v","error","-y","-i",out,"-af","loudnorm=I=-16:TP=-1.5:LRA=11","-ar","44100","-b:a","160k",out[:-4]+".mp3"],check=True)
print(out,"duree",round(N/SR,1),"s ; dernier mot a",round(voices[-1][0]+len(voices[-1][1])/SR,1),"; voix",len(voices),"sfx",len(shots),"nappes",len(beds))
