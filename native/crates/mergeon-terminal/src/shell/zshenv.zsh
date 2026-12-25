# Integración de Mergeon con zsh: emite las marcas de comando (OSC 133) que
# pintan la raya de cada comando y permiten saltar entre ellos.
#
# Mergeon lanza zsh con ZDOTDIR apuntando a la carpeta de este archivo, que
# devuelve ZDOTDIR a su valor, prepara los hooks y carga el .zshenv de siempre;
# el resto de archivos los lee zsh por su cuenta. No se modifica ningún archivo
# del usuario.
#
# Para apagarla: MERGEON_SHELL_INTEGRATION=off en ~/.zshrc.

if [[ -n ${MERGEON_USER_ZDOTDIR+x} ]]; then
  export ZDOTDIR=$MERGEON_USER_ZDOTDIR
  unset MERGEON_USER_ZDOTDIR
else
  unset ZDOTDIR
fi

# Las funciones van antes de los archivos del usuario: sus alias no las tocan.
if [[ -o interactive ]]; then
  typeset -gi __mergeon_ran=0

  __mergeon_preexec() {
    __mergeon_ran=1
    builtin printf '\e]133;C\a'
  }

  __mergeon_precmd() {
    builtin local code=$? percent=0
    [[ -o prompt_percent ]] && percent=1
    builtin emulate -L zsh
    if [[ ${MERGEON_SHELL_INTEGRATION-} == off ]]; then
      precmd_functions=(${precmd_functions:#__mergeon_precmd})
      preexec_functions=(${preexec_functions:#__mergeon_preexec})
      builtin return
    fi
    # Un Enter en vacío no es un comando y no informa nada.
    if (( __mergeon_ran )); then
      __mergeon_ran=0
      builtin printf '\e]133;D;%s\a' $code
    fi
    # Detrás de los temas que rehacen el prompt en su propio precmd.
    if [[ ${precmd_functions[-1]} != __mergeon_precmd ]]; then
      precmd_functions=(${precmd_functions:#__mergeon_precmd} __mergeon_precmd)
    fi
    (( percent )) || builtin return
    builtin local a=$'%{\e]133;A\a%}' b=$'%{\e]133;B\a%}'
    PS1=${PS1//$a/}
    PS1=${PS1//$b/}
    # Un `%` suelto al final se comería la marca.
    [[ ${${PS1##*[^%]}//\%\%/} == % ]] && b=
    PS1=$a$PS1$b
  }

  typeset -ga precmd_functions preexec_functions
  precmd_functions+=(__mergeon_precmd)
  preexec_functions+=(__mergeon_preexec)
fi

if [[ -r ${ZDOTDIR-$HOME}/.zshenv ]]; then
  source ${ZDOTDIR-$HOME}/.zshenv
fi
