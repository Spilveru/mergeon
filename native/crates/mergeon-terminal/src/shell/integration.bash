# Integración de Mergeon con bash: emite las marcas de comando (OSC 133) que
# pintan la raya de cada comando y permiten saltar entre ellos.
#
# Mergeon lanza `bash --posix -l` con ENV apuntando aquí: en modo POSIX bash lee
# solo este archivo, que vuelve al modo normal y carga los de siempre en el mismo
# orden que un shell de login. No se modifica ningún archivo del usuario.
#
# Para apagarla: MERGEON_SHELL_INTEGRATION=off en ~/.bashrc o ~/.bash_profile.

if [ -n "${MERGEON_USER_ENV+x}" ]; then
  export ENV="$MERGEON_USER_ENV"
  unset MERGEON_USER_ENV
else
  unset ENV
fi
set +o posix
shopt -u inherit_errexit 2>/dev/null
# El modo POSIX cambia el archivo de historial y cada cuánto mira el correo.
if [ "${HISTFILE-}" = "$HOME/.sh_history" ]; then
  HISTFILE="$HOME/.bash_history"
fi

if [ "${MAILCHECK-}" = 600 ]; then MAILCHECK=60; fi

# Las funciones van antes de los archivos del usuario: sus alias no las tocan.

# Primera de PROMPT_COMMAND: cómo terminó el último comando. Un Enter en vacío
# no es un comando y no informa nada.
__mergeon_status() {
  builtin local code=$?
  if [[ -n ${__mergeon_ran-} ]]; then
    __mergeon_ran=''
    builtin printf '\e]133;D;%s\a' "$code"
  fi
  builtin return "$code"
}

# Última de PROMPT_COMMAND: envuelve el prompt tal como quedó (hay temas que lo
# rehacen cada vez y herramientas, como virtualenv, que le agregan texto).
__mergeon_prompt() {
  builtin local code=$? a='\[\e]133;A\a\]' b='\[\e]133;B\a\]'
  # PS0 se expande en el propio shell justo antes de ejecutar: la aritmética
  # anota que hubo un comando y no imprime nada.
  builtin local c='${__mergeon_none:$((__mergeon_ran=1,0)):0}\e]133;C\a'
  PS1=${PS1-}
  PS1=${PS1//"$a"/}
  PS1=$a${PS1//"$b"/}$b
  PS0=${PS0-}
  PS0=$c${PS0//"$c"/}
  builtin return "$code"
}

if [ -r /etc/profile ]; then . /etc/profile; fi
if [ -r ~/.bash_profile ]; then
  . ~/.bash_profile
elif [ -r ~/.bash_login ]; then
  . ~/.bash_login
elif [ -r ~/.profile ]; then
  . ~/.profile
fi

# PS0 existe desde bash 4.4; los anteriores quedan como un shell normal.
if [[ ${MERGEON_SHELL_INTEGRATION-} != off ]] && shopt -q promptvars &&
  ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404)); then
  __mergeon_none=''
  __mergeon_ran=''
  if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 501)) &&
    [[ $(declare -p PROMPT_COMMAND 2>/dev/null) == 'declare -a'* ]]; then
    PROMPT_COMMAND=(__mergeon_status "${PROMPT_COMMAND[@]}" __mergeon_prompt)
  else
    # Con `${…+…}`, un bash hijo que herede PROMPT_COMMAND no busca funciones
    # que no tiene.
    PROMPT_COMMAND='${__mergeon_none+__mergeon_status}'$'\n'"${PROMPT_COMMAND-}"$'\n''${__mergeon_none+__mergeon_prompt}'
  fi
else
  unset -f __mergeon_status __mergeon_prompt
fi
